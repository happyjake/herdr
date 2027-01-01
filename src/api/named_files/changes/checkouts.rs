//! The checkouts a pane reaches: the one that holds its working folder, the
//! checkouts of the files it named, and every other checkout git lists for
//! those repositories.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use crate::api::schema::{CheckoutEntry, PaneCheckouts, PaneCheckoutsParams, ResponseResult};
use crate::api::ApiRequestSender;
use crate::platform::named_file::Facts;

use super::super::{
    open::OpenState,
    policy::{Policy, Refusal},
    Listing, PaneFiles, SharedNamedFiles,
};
use super::checkout::snapshot::ComparisonStamp;
use super::checkout::{self, ms, oid, required, trim, Answer, Query, Work};
use super::git_lane::{Command, Git, Lane, Ready};
use super::repository::{DiscoveryError, Repository};
use super::search::{history, index};
use super::{
    checkout_id, failure, remaining, reply, Context, FamilyPane, PrepareError, HOLD, RETRY_MS,
};

const CHECKOUT_LIMIT: usize = 40;
pub(super) const REPOSITORY_LIMIT: usize = 16;
const CUT_FILES: usize = 256;
const GRANTS_PER_PANE: usize = 256;
// A kept count older than the chip's poll is shown and refreshed behind it.
const COUNT_REFRESH: Duration = Duration::from_secs(15);
// Count jobs a list starts leave this many of the lane's slots to others.
pub(super) const COUNT_RESERVE: usize = 2;
const WORKTREE_ENTRIES: usize = 256;

/// The repositories a pane reaches.
#[derive(Clone)]
pub(super) struct Reach {
    /// The checkout that holds the pane's working folder.
    pub(super) own: Option<Repository>,
    /// One checkout per repository, ordered by own, family, written and Named
    /// reach, at most sixteen.
    pub(super) repositories: Vec<Repository>,
    pub(super) family: Vec<Repository>,
    pub(super) written: Vec<Repository>,
    pub(super) named: Vec<NamedReach>,
}

#[derive(Clone)]
pub(super) struct NamedReach {
    pub(super) repo: Repository,
    pub(super) witness: NamedWitness,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum NamedWitness {
    File { path: PathBuf, seq: u64 },
    Folder(String),
}

impl NamedReach {
    pub(super) fn folder(repo: Repository, id: String) -> Self {
        Self {
            repo,
            witness: NamedWitness::Folder(id),
        }
    }

    pub(super) fn same_witness(&self, other: &Self) -> bool {
        self.witness == other.witness
    }

    pub(super) fn recheck(&self, walk: &mut Walk<'_>, table: &PaneFiles) -> Option<Repository> {
        let policy = walk.policy;
        let found = match &self.witness {
            NamedWitness::File { path, seq } => {
                let file = table.named_entry(path, *seq)?.judged(policy)??;
                let root = walk.root_of(file.canonical.parent()?)?;
                walk.repository(&root)?
            }
            NamedWitness::Folder(id) => {
                let folder = table.tree.opened_folder(id)?;
                rules_for_named_folder(walk, policy, &folder)?
            }
        };
        (found == self.repo).then_some(found)
    }
}

/// Reach starts with the pane, its family and their held written repositories.
/// Named files fill the remaining places.
pub(super) fn reach(
    cwd: Option<&Path>,
    family: &[(Repository, FamilyPane)],
    table: &PaneFiles,
    policy: &Policy,
    written: &super::View,
) -> Reach {
    reach_until(cwd, family, table, policy, None, written)
}

/// As [`reach`], stopping once the repository of `wanted` is in reach.
fn reach_until(
    cwd: Option<&Path>,
    family: &[(Repository, FamilyPane)],
    table: &PaneFiles,
    policy: &Policy,
    wanted: Option<&Path>,
    written: &super::View,
) -> Reach {
    let mut reach = independent_reach(
        cwd,
        family,
        policy,
        written.repos().into_iter().map(|candidate| candidate.repo),
    );
    add_named_reach(&mut reach, table, policy, wanted);
    reach
}

pub(super) fn independent_reach(
    cwd: Option<&Path>,
    family: &[(Repository, FamilyPane)],
    policy: &Policy,
    written: impl IntoIterator<Item = Repository>,
) -> Reach {
    let mut reach = family_reach(cwd, family, policy);
    add_written_reach(&mut reach, written);
    reach
}

pub(super) fn add_written_reach(reach: &mut Reach, written: impl IntoIterator<Item = Repository>) {
    let mut written_commons = HashSet::new();
    for repo in written {
        if written_commons.contains(&repo.common_dir) {
            continue;
        }
        if !reach
            .repositories
            .iter()
            .any(|held| held.common_dir == repo.common_dir)
        {
            if reach.repositories.len() >= REPOSITORY_LIMIT {
                continue;
            }
            reach.repositories.push(repo.clone());
        }
        written_commons.insert(repo.common_dir.clone());
        reach.written.push(repo);
    }
}

pub(super) fn family_reach(
    cwd: Option<&Path>,
    family: &[(Repository, FamilyPane)],
    policy: &Policy,
) -> Reach {
    from_family(cwd.and_then(|cwd| discover_for_pane(cwd, policy)), family)
}

pub(super) fn from_family(own: Option<Repository>, family: &[(Repository, FamilyPane)]) -> Reach {
    let mut repositories = Vec::new();
    let mut commons = HashSet::new();
    if let Some(own) = &own {
        commons.insert(own.common_dir.clone());
        repositories.push(own.clone());
    }
    let mut family_roots: HashSet<_> = own.iter().map(|repo| &repo.root).collect();
    let mut started = Vec::new();
    for (repo, _) in family {
        if !commons.contains(&repo.common_dir) {
            if repositories.len() >= REPOSITORY_LIMIT {
                continue;
            }
            commons.insert(repo.common_dir.clone());
            repositories.push(repo.clone());
        }
        if family_roots.insert(&repo.root) {
            started.push(repo.clone());
        }
    }
    Reach {
        own,
        repositories,
        family: started,
        written: Vec::new(),
        named: Vec::new(),
    }
}

pub(super) fn add_named_reach(
    reach: &mut Reach,
    table: &PaneFiles,
    policy: &Policy,
    wanted: Option<&Path>,
) {
    walk_named_reach(reach, table, policy, wanted, false);
}

fn walk_named_reach(
    reach: &mut Reach,
    table: &PaneFiles,
    policy: &Policy,
    wanted: Option<&Path>,
    count_cut: bool,
) -> usize {
    // Keep alternate witnesses for Named and Written reach. Independently
    // reached roots do not need a Named witness for this judgment.
    let written: HashSet<_> = reach
        .written
        .iter()
        .map(|repo| repo.common_dir.clone())
        .collect();
    let mut commons: HashMap<_, _> = reach
        .repositories
        .iter()
        .map(|repo| (repo.common_dir.clone(), written.contains(&repo.common_dir)))
        .collect();
    let mut witness_roots = None;
    let mut walk = Walk::new(policy);
    let mut cut = HashSet::new();
    let mut extra_files = 0;
    let mut lookups = 0;

    for entry in named_in_order(table) {
        let full = reach.repositories.len() >= REPOSITORY_LIMIT;
        if wanted.is_some_and(|wanted| full || commons.contains_key(wanted)) {
            break;
        }
        let count_this = full
            && count_cut
            && entry.is_file()
            && extra_files < CUT_FILES
            && cut.len() < REPOSITORY_LIMIT;
        if count_this {
            extra_files += 1;
        }
        let Some(folder) = entry.folder() else {
            continue;
        };
        // After admitting the last repository, only the checkouts admitted
        // by this judgment can supply more witnesses. The cut scan is the
        // sole exception that resolves additional repositories.
        if full && !count_this {
            let roots = witness_roots.get_or_insert_with(|| {
                let mut roots = HashSet::new();
                for repo in reach.repositories.iter().chain(&reach.written) {
                    if commons.get(&repo.common_dir) == Some(&true)
                        && roots.insert(repo.root.clone())
                    {
                        if repo.common_dir.ends_with(".git") {
                            roots.extend(repo.common_dir.parent().map(Path::to_path_buf));
                        }
                        roots.extend(repo.linked_roots(policy, WORKTREE_ENTRIES));
                    }
                }
                roots
            });
            if !roots.iter().any(|root| folder.starts_with(root)) {
                continue;
            }
        }
        lookups += 1;
        let Some(repo) = walk.root_of(folder).and_then(|root| walk.repository(&root)) else {
            continue;
        };
        let accepts = |repo: &Repository| match commons.get(&repo.common_dir) {
            Some(alternate) => *alternate && wanted.is_none(),
            None => !full || count_this,
        };
        if !accepts(&repo) {
            continue;
        }
        let Some(named) = entry.judge(&mut walk, repo) else {
            continue;
        };
        if !accepts(&named.repo) {
            continue;
        }
        let common = named.repo.common_dir.clone();
        if full && !commons.contains_key(&common) {
            cut.insert(common);
            continue;
        }
        if commons.insert(common, true).is_none() {
            reach.repositories.push(named.repo.clone());
        }
        reach.named.push(named);
    }
    log_reach_lookups(lookups);
    cut.len()
}

enum Naming {
    File(super::super::IdEntry),
    Folder(String, Arc<super::ListedFile>),
}

impl Naming {
    fn is_file(&self) -> bool {
        matches!(self, Self::File(_))
    }

    fn folder(&self) -> Option<&Path> {
        match self {
            Self::File(entry) => entry.file.canonical.parent(),
            Self::Folder(_, folder) => Some(&folder.canonical),
        }
    }

    fn judge(self, walk: &mut Walk<'_>, repo: Repository) -> Option<NamedReach> {
        match self {
            Self::File(entry) => {
                // A rejudged file may now lie in another repository.
                let judged = entry.judged(walk.policy)??;
                let root = walk.root_of(judged.canonical.parent()?)?;
                Some(NamedReach {
                    repo: walk.repository(&root)?,
                    witness: NamedWitness::File {
                        path: entry.original.canonical.clone(),
                        seq: entry.seq,
                    },
                })
            }
            Self::Folder(id, folder) => {
                walk.policy.named_folder(&folder).ok()?;
                Some(NamedReach::folder(repo, id))
            }
        }
    }
}

fn named_in_order(table: &PaneFiles) -> impl Iterator<Item = Naming> {
    let mut files = table.named_entries().into_iter().peekable();
    let mut folders = table.tree.opened_folders().into_iter().peekable();
    std::iter::from_fn(move || {
        if let Some(file) = files.peek() {
            if folders.peek().is_none_or(|(at, ..)| file.named_at >= *at) {
                return files.next().map(Naming::File);
            }
        }
        folders
            .next()
            .map(|(_, id, folder)| Naming::Folder(id, folder))
    })
}

fn log_reach_lookups(lookups: usize) {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("HERDR_TEST_NAMED_REACH_LOG") {
        use std::io::Write as _;
        if let Ok(mut log) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(log, "{lookups}");
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = lookups;
}

pub(super) fn extend_named_reach(
    reach: &mut Reach,
    named: &[NamedReach],
    table: &PaneFiles,
    policy: &Policy,
) {
    let mut walk = Walk::new(policy);
    let mut witnessed: HashSet<_> = reach
        .named
        .iter()
        .map(|named| named.repo.common_dir.clone())
        .chain(reach.written.iter().map(|repo| repo.common_dir.clone()))
        .collect();
    let mut seen: HashSet<_> = reach.named.iter().map(|named| &named.witness).collect();
    let mut alternatives = Vec::new();
    for observed in named {
        if seen.contains(&observed.witness) {
            continue;
        }
        let common = &observed.repo.common_dir;
        if !witnessed.contains(common) {
            if reach.repositories.len() >= REPOSITORY_LIMIT
                || reach
                    .repositories
                    .iter()
                    .any(|held| &held.common_dir == common)
            {
                continue;
            }
            let Some(repo) = observed.recheck(&mut walk, table) else {
                continue;
            };
            witnessed.insert(common.clone());
            reach.repositories.push(repo);
        }
        // Keep the bounded alternatives for the next judgment. Once one
        // witness passes, this judgment does not depend on the rest.
        seen.insert(&observed.witness);
        alternatives.push(observed.clone());
    }
    reach.named.extend(alternatives);
}

fn rules_for_named_folder(
    walk: &mut Walk<'_>,
    policy: &Policy,
    folder: &super::ListedFile,
) -> Option<Repository> {
    let root = walk.root_of(&folder.canonical)?;
    let repo = walk.repository(&root)?;
    policy.named_folder(folder).ok()?;
    Some(repo)
}

pub(super) fn resolve_family(context: &Context, policy: &Policy) -> Vec<(Repository, FamilyPane)> {
    let mut repos = HashMap::new();
    context
        .reach
        .family
        .iter()
        .filter_map(|pane| {
            let cwd = pane.working_folder()?;
            let repo = repos
                .entry(cwd.clone())
                .or_insert_with(|| discover_for_pane(&cwd, policy));
            Some((repo.clone()?, pane.clone()))
        })
        .collect()
}

/// One request's walk over the named files' folders: each folder is looked
/// at once and each checkout resolved once.
pub(in crate::api::named_files) struct Walk<'a> {
    policy: &'a Policy,
    /// The checkout root each folder visited leads to, or none.
    leads: HashMap<PathBuf, Option<PathBuf>>,
    resolved: HashMap<PathBuf, Option<Repository>>,
}

impl<'a> Walk<'a> {
    pub(in crate::api::named_files) fn new(policy: &'a Policy) -> Self {
        Self {
            policy,
            leads: HashMap::new(),
            resolved: HashMap::new(),
        }
    }

    /// The first folder at or above `folder` that holds a `.git`, as
    /// discovery finds it. A walk that meets a folder already visited stops
    /// there: every folder below it was looked at for a `.git` of its own.
    pub(in crate::api::named_files) fn root_of(&mut self, folder: &Path) -> Option<PathBuf> {
        let mut visited = Vec::new();
        let mut found = None;
        for ancestor in folder.ancestors() {
            if let Some(known) = self.leads.get(ancestor) {
                found = known.clone();
                break;
            }
            visited.push(ancestor.to_path_buf());
            match ancestor.join(".git").symlink_metadata() {
                Ok(_) => {
                    found = Some(ancestor.to_path_buf());
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => break,
            }
        }
        for folder in visited {
            self.leads.insert(folder, found.clone());
        }
        found
    }

    pub(in crate::api::named_files) fn repository(&mut self, root: &Path) -> Option<Repository> {
        let policy = self.policy;
        self.resolved
            .entry(root.to_path_buf())
            .or_insert_with(|| may_give(root, policy).ok())
            .clone()
    }
}

// Discovery has already read the checkout at this exact root. Only
// the hand-over checks for its name and main checkout remain.
pub(super) fn discover_for_pane(cwd: &Path, policy: &Policy) -> Option<Repository> {
    let repo = Repository::discover(cwd, policy).ok()?;
    if policy.judge_place(&repo.root).ok()? != repo.root {
        return None;
    }
    main_checkout(&repo, policy).ok()?;
    Some(repo)
}

/// The checkout at `root` when a pane may be given it: the hand-over rule's
/// judgment of the place allows the root, and the lane's check accepts the
/// checkout at the place that judgment returns.
pub(super) fn may_give(root: &Path, policy: &Policy) -> Result<Repository, DiscoveryError> {
    let place = policy.judge_place(root).map_err(|refusal| match refusal {
        Refusal::Gone => DiscoveryError::Missing,
        Refusal::Refused => DiscoveryError::Refused,
    })?;
    let repo = Repository::at(&place, policy)?;
    main_checkout(&repo, policy)?;
    Ok(repo)
}

/// A linked checkout can be given only when its main checkout can be given
/// too. For a bare repository this is its administrative directory.
pub(super) fn main_checkout(
    repo: &Repository,
    policy: &Policy,
) -> Result<Option<Repository>, DiscoveryError> {
    if repo.git_dir == repo.common_dir {
        return Ok(Some(repo.clone()));
    }
    if super::named_commits::bare(repo).map_err(DiscoveryError::config_error)? {
        return policy
            .judge_git_place(&repo.common_dir)
            .map(|_| None)
            .map_err(|_| DiscoveryError::Refused);
    }
    let main = repo
        .common_dir
        .parent()
        .filter(|_| repo.common_dir.ends_with(".git"))
        .ok_or(DiscoveryError::Refused)?;
    let root = policy
        .judge_place(main)
        .map_err(|_| DiscoveryError::Refused)?;
    // A linked checkout in the server area may use Git storage in
    // the home directory without exposing home as a checkout.
    let storage_only = repo.external.is_none() && policy.is_home(&root);
    let checked = if storage_only {
        Repository::resolve_storage(&root, policy)
    } else {
        Repository::at(&root, policy)
    }
    .map_err(|error| match error {
        DiscoveryError::Changing => error,
        _ => DiscoveryError::Refused,
    })?;
    if checked.common_dir != repo.common_dir || checked.git_dir != repo.common_dir {
        return Err(DiscoveryError::Refused);
    }
    Ok((!storage_only).then_some(checked))
}

/// The checkout at `root` when this pane may use it now: the pane's own
/// checkout, judged as the calls without an id judge it, or one it may be
/// given, of a repository it reaches. Every id that names a checkout is
/// judged by this at each use, and answers as an id never given when the
/// pane may not use that checkout, whatever the reason.
pub(super) fn reached(
    table: &PaneFiles,
    context: &Context,
    cwd: Option<&Path>,
    root: &Path,
    policy: &Policy,
) -> Option<Repository> {
    if let Some(own) = cwd.and_then(|cwd| Repository::discover(cwd, policy).ok()) {
        if own.root == root {
            return Some(own);
        }
    }
    reached_given(table, context, cwd, root, policy)
}

/// The checkout at `root` when this pane may be given it and reaches its
/// repository.
pub(super) fn reached_given(
    table: &PaneFiles,
    context: &Context,
    cwd: Option<&Path>,
    root: &Path,
    policy: &Policy,
) -> Option<Repository> {
    let repo = may_give(root, policy)
        .ok()
        .filter(|repo| repo.root == root)?;
    let family = resolve_family(context, policy);
    let written = context.written.view_for_policy(policy);
    reach_until(
        cwd,
        &family,
        table,
        policy,
        Some(&repo.common_dir),
        &written,
    )
    .repositories
    .iter()
    .any(|reached| reached.common_dir == repo.common_dir)
    .then_some(repo)
}

/// When a pane's pass over its missing and old counts started, and when its
/// client last asked.
#[derive(Debug, Default)]
pub(in crate::api::named_files) struct CountFill(Option<(Instant, Instant)>);

/// The checkout ids a pane was given, so a later request can name one.
#[derive(Debug, Default)]
pub(in crate::api::named_files) struct Grants {
    roots: HashMap<String, (PathBuf, u64)>,
    sequence: u64,
}

/// An id and root whose checkout and main checkout have passed hand-over.
#[derive(Clone)]
pub(super) struct Grant {
    id: String,
    pub(super) root: PathBuf,
    pub(super) main: Option<PathBuf>,
}

impl Grant {
    pub(super) fn check(repo: &Repository, policy: &Policy) -> Option<Self> {
        Self::recheck(repo, policy, None).ok()
    }

    pub(super) fn recheck(
        repo: &Repository,
        policy: &Policy,
        project: Option<&super::repository::Project>,
    ) -> Result<Self, DiscoveryError> {
        let place = policy
            .judge_place(&repo.root)
            .map_err(|_| DiscoveryError::Refused)?;
        if place != repo.root {
            return Err(DiscoveryError::Refused);
        }
        // For a single external checkout the same complete set of
        // stamps can confirm it again after waiting for Git.
        let confirmed = project.is_some_and(|held| {
            held.roots.len() == 1 && held.main.as_ref() == Some(repo) && held.current()
        });
        if !confirmed && Repository::at(&place, policy)? != *repo {
            return Err(DiscoveryError::Refused);
        }
        let main = main_checkout(repo, policy)?.map(|main| main.root);
        Ok(Self {
            main,
            ..Self::given(repo)
        })
    }

    fn given(repo: &Repository) -> Self {
        Self {
            id: checkout_id(&repo.root),
            root: repo.root.clone(),
            main: None,
        }
    }
}

impl Grants {
    pub(super) fn grant(&mut self, given: &[Grant]) {
        for Grant { id, root, .. } in given {
            self.sequence += 1;
            self.roots.insert(id.clone(), (root.clone(), self.sequence));
        }
        let excess = self.roots.len().saturating_sub(GRANTS_PER_PANE);
        if excess == 0 {
            return;
        }
        let spared: HashSet<_> = given.iter().map(|grant| grant.id.as_str()).collect();
        let mut oldest: Vec<_> = self
            .roots
            .iter()
            .filter(|(id, _)| !spared.contains(id.as_str()))
            .map(|(id, (_, used))| (*used, id.clone()))
            .collect();
        oldest.sort_unstable();
        for (_, id) in oldest.into_iter().take(excess) {
            self.roots.remove(&id);
        }
    }

    pub(super) fn root(&self, id: &str) -> Option<PathBuf> {
        self.roots.get(id).map(|(root, _)| root.clone())
    }
}

/// The checkout `id` names, when this pane was given it in an answer and
/// still reaches it: its root is still a checkout the hand-over rule
/// allows, of a repository the pane reaches.
pub(super) fn granted(
    table: &PaneFiles,
    context: &Context,
    cwd: Option<&Path>,
    id: &str,
    policy: &Policy,
) -> Option<Repository> {
    let root = table
        .checkouts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .root(id)?;
    let judged_at = Instant::now();
    let Some(repo) = reached_given(table, context, cwd, &root, policy) else {
        table.tree.forget_checkout(&root, judged_at);
        return None;
    };
    (checkout_id(&repo.root) == id).then_some(repo)
}

/// The files a list of worktrees is read from: the comparison's inputs and
/// git's records of the linked worktrees.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Stamp {
    comparison: ComparisonStamp,
    admin: Option<(SystemTime, u64)>,
    worktrees: BTreeMap<PathBuf, Option<Facts>>,
}

impl fmt::Debug for Stamp {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Stamp")
    }
}

impl Stamp {
    pub(super) fn read(repo: &Repository) -> Option<Self> {
        let comparison = ComparisonStamp::read(repo)?;
        let folder = repo.common_dir.join("worktrees");
        let admin = match folder.symlink_metadata() {
            Ok(metadata) if metadata.is_dir() => Some((metadata.modified().ok()?, metadata.len())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            _ => return None,
        };
        let mut worktrees = BTreeMap::new();
        // The main checkout's HEAD, which a linked worktree's own stamp
        // does not hold.
        let head = repo.common_dir.join("HEAD");
        worktrees.insert(head.clone(), index::facts(&head).ok()?);
        if admin.is_some() {
            for (count, entry) in std::fs::read_dir(&folder).ok()?.enumerate() {
                if count >= WORKTREE_ENTRIES {
                    return None;
                }
                let entry = entry.ok()?.path();
                for name in ["HEAD", "gitdir", "locked"] {
                    let path = entry.join(name);
                    let facts = index::facts(&path).ok()?;
                    worktrees.insert(path, facts);
                }
            }
        }
        Some(Self {
            comparison,
            admin,
            worktrees,
        })
    }
}

pub(super) struct Worktrees {
    /// The folder name of the repository's main checkout.
    repo: String,
    main_root: PathBuf,
    checkouts: Vec<Worktree>,
    pub(super) default_ref: Option<(String, String)>,
    pub(super) took_ms: u64,
}

pub(super) struct WorkFacts {
    pub(super) checkout: Option<crate::api::schema::ChangeCheckout>,
    pub(super) repo: String,
    pub(super) ahead: Option<u64>,
}

impl Worktrees {
    fn default_branch(&self) -> Option<&str> {
        self.default_ref.as_ref().map(|(name, _)| name.as_str())
    }
    pub(super) fn held_entry(&self, repo: &Repository) -> Option<CheckoutEntry> {
        let row = self.checkouts.iter().find(|row| row.root == repo.root)?;
        Some(self.entry(row, repo, &self.main_root, false))
    }

    fn entry(
        &self,
        worktree: &Worktree,
        repo: &Repository,
        main_root: &Path,
        own: bool,
    ) -> CheckoutEntry {
        CheckoutEntry {
            id: checkout_id(&repo.root),
            repo: folder_name(main_root),
            name: folder_name(&repo.root),
            branch: worktree.branch.clone(),
            default_branch: self.default_branch().map(str::to_owned),
            on_default: self.default_ref.is_some()
                && worktree.branch.as_deref() == self.default_branch(),
            own,
            main: worktree.main,
            work: false,
            ahead: worktree.ahead,
            total: None,
            hidden: None,
        }
    }

    pub(super) fn work_header(&self, repo: &Repository, policy: &Policy) -> io::Result<WorkFacts> {
        let row = self.checkouts.iter().find(|row| row.root == repo.root);
        // Git can list the administrative directory for a checkout with a
        // separate git directory, as it does for a submodule. The lane has
        // already checked that directory and the pinned checkout.
        let administrative_root =
            row.is_none() && self.main_root == repo.git_dir && repo.git_dir == repo.common_dir;
        if !administrative_root && super::named_commits::main_root(repo, policy).is_none() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let checkout = row.map(|row| crate::api::schema::ChangeCheckout {
            id: checkout_id(&repo.root),
            name: folder_name(&repo.root),
            branch: row.branch.clone(),
            on_default: self.default_ref.is_some()
                && row.branch.as_deref() == self.default_branch(),
            default_branch: self.default_branch().map(str::to_owned),
        });
        let ahead = row
            .or_else(|| {
                administrative_root
                    .then(|| self.checkouts.iter().find(|row| row.root == repo.git_dir))
                    .flatten()
            })
            .and_then(|row| row.ahead);
        let label = if administrative_root {
            folder_name(&repo.root)
        } else {
            self.repo.clone()
        };
        Ok(WorkFacts {
            checkout,
            repo: label,
            ahead,
        })
    }

    pub(super) fn search_header(
        &self,
        repo: &Repository,
        policy: &Policy,
    ) -> io::Result<crate::api::schema::WorkCheckout> {
        let facts = self.work_header(repo, policy)?;
        let checkout = match facts.checkout {
            Some(checkout) => checkout,
            None => {
                let branch = match self.checkouts.iter().find(|row| row.root == repo.git_dir) {
                    Some(row) => row.branch.clone(),
                    // A linked worktree moved by hand is still listed at its
                    // old place. Its own HEAD names the branch.
                    None => checkout::index_branch(repo)?,
                };
                crate::api::schema::ChangeCheckout {
                    id: checkout_id(&repo.root),
                    name: folder_name(&repo.root),
                    on_default: self.default_ref.is_some()
                        && branch.as_deref() == self.default_branch(),
                    branch,
                    default_branch: self.default_branch().map(str::to_owned),
                }
            }
        };
        Ok(crate::api::schema::WorkCheckout {
            repo: facts.repo,
            checkout,
        })
    }
}

struct Worktree {
    root: PathBuf,
    branch: Option<String>,
    ahead: Option<u64>,
    main: bool,
}

#[derive(Default)]
struct Listed {
    path: PathBuf,
    head: Option<String>,
    branch: Option<String>,
    bare: bool,
    prunable: bool,
}

/// Reads a repository's worktrees with three data commands: the worktrees
/// with their heads and branches; the configured default branch; and the
/// default branch's candidates, each with how far every worktree's head is
/// ahead of it.
pub(super) fn read(git: &Git<'_>, repo: &Repository) -> io::Result<Worktrees> {
    let start = Instant::now();
    let root = &repo.root;
    let listed = parse_worktrees(&required(git, root, Command::Worktrees, &[], None)?)?;
    let first = listed.first().ok_or_else(checkout::invalid)?;
    let configured = git.output(root, Command::Default, &[], None)?;
    let configured = configured
        .as_deref()
        .and_then(|bytes| std::str::from_utf8(trim(bytes)).ok())
        .map(|branch| {
            branch
                .strip_prefix("refs/heads/")
                .unwrap_or(branch)
                .to_owned()
        });
    let mut heads: Vec<&str> = listed
        .iter()
        .filter(|worktree| !worktree.bare)
        .filter_map(|worktree| worktree.head.as_deref())
        .collect();
    heads.sort_unstable();
    heads.dedup();
    let mut format = String::from("--format=%(refname)%00%(objectname)%00%(symref)");
    for head in &heads {
        format.push_str("%00%(ahead-behind:");
        format.push_str(head);
        format.push(')');
    }
    // A symbolic origin HEAD is a loose file in a files ref store: the
    // candidates are then known before git runs, and only they are read.
    let origin = origin_head(repo);
    let mut patterns = Vec::new();
    match &origin {
        Some(origin) => {
            for branch in [
                configured.as_deref(),
                origin.as_deref(),
                Some("main"),
                Some("master"),
            ]
            .into_iter()
            .flatten()
            .filter(|branch| plain_branch(branch))
            {
                let pattern = format!("refs/heads/{branch}");
                if !patterns.contains(&pattern) {
                    patterns.push(pattern);
                }
            }
        }
        None => {
            patterns.push("refs/heads".to_owned());
            patterns.push("refs/remotes/origin/HEAD".to_owned());
        }
    }
    let output = if patterns.is_empty() {
        Vec::new()
    } else {
        let args: Vec<_> = std::iter::once(format.as_str())
            .chain(patterns.iter().map(String::as_str))
            .map(OsStr::new)
            .collect();
        required(git, root, Command::Tips, &args, None)?
    };
    let mut locals = HashMap::new();
    let mut listed_origin = None;
    for line in output.split(|&byte| byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split(|&byte| byte == 0);
        let name = fields.next().ok_or_else(checkout::invalid)?;
        let tip = oid(fields.next().ok_or_else(checkout::invalid)?)?;
        let symref = fields.next().ok_or_else(checkout::invalid)?;
        let counts = heads
            .iter()
            .map(|_| ahead_behind(fields.next().ok_or_else(checkout::invalid)?))
            .collect::<io::Result<Vec<_>>>()?;
        if name == b"refs/remotes/origin/HEAD" {
            listed_origin = symref
                .strip_prefix(b"refs/remotes/origin/")
                .and_then(|target| std::str::from_utf8(target).ok())
                .map(str::to_owned);
        } else if let Some(branch) = name
            .strip_prefix(b"refs/heads/")
            .and_then(|branch| std::str::from_utf8(branch).ok())
        {
            locals.insert(branch, (tip, counts));
        }
    }
    let origin = origin.unwrap_or(listed_origin);
    let default = checkout::default_rule(configured.as_deref(), origin.as_deref(), &locals);
    let checkouts = listed
        .iter()
        .enumerate()
        .filter(|(_, worktree)| !worktree.bare && !worktree.prunable)
        .map(|(position, worktree)| Worktree {
            root: worktree.path.clone(),
            branch: worktree.branch.clone(),
            // A head the default branch holds is 0 ahead; so is an unborn one.
            ahead: default.map(|(_, (_, counts))| match &worktree.head {
                None => 0,
                Some(head) => heads
                    .iter()
                    .position(|candidate| candidate == head)
                    .map_or(0, |at| counts[at].1),
            }),
            main: position == 0,
        })
        .collect();
    Ok(Worktrees {
        repo: folder_name(&first.path),
        main_root: first.path.clone(),
        checkouts,
        default_ref: default.map(|(branch, (tip, _))| (branch.to_owned(), (*tip).to_owned())),
        took_ms: ms(start.elapsed()),
    })
}

/// The branch `refs/remotes/origin/HEAD` points at, read from the ref store
/// on disk; `None` when the store cannot say (a reftable).
pub(super) fn origin_head(repo: &Repository) -> Option<Option<String>> {
    if repo.common_dir.join("reftable").symlink_metadata().is_ok() {
        return None;
    }
    match history::read_ref(&repo.common_dir.join("refs/remotes/origin/HEAD")) {
        Ok(Some(value)) => Some(
            value
                .strip_prefix("ref: refs/remotes/origin/")
                .map(str::to_owned),
        ),
        Ok(None) => Some(None),
        Err(_) => None,
    }
}

/// A branch name that names one ref and is no pattern or option.
fn plain_branch(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.starts_with('-')
        && !branch
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '*' | '?' | '[' | '\\' | ' '))
        && Path::new(branch)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

fn ahead_behind(field: &[u8]) -> io::Result<(u64, u64)> {
    let text = std::str::from_utf8(field).map_err(|_| checkout::invalid())?;
    let (ahead, behind) = text.split_once(' ').ok_or_else(checkout::invalid)?;
    Ok((
        ahead.parse().map_err(|_| checkout::invalid())?,
        behind.parse().map_err(|_| checkout::invalid())?,
    ))
}

fn parse_worktrees(bytes: &[u8]) -> io::Result<Vec<Listed>> {
    let mut list = Vec::new();
    let mut current: Option<Listed> = None;
    for record in bytes.split(|&byte| byte == 0) {
        if record.is_empty() {
            list.extend(current.take());
            continue;
        }
        if let Some(path) = record.strip_prefix(b"worktree ") {
            list.extend(current.take());
            current = Some(Listed {
                path: absolute_path(path)?,
                ..Listed::default()
            });
            continue;
        }
        let worktree = current.as_mut().ok_or_else(checkout::invalid)?;
        if let Some(head) = record.strip_prefix(b"HEAD ") {
            let head = oid(head)?;
            worktree.head = head
                .bytes()
                .any(|byte| byte != b'0')
                .then(|| head.to_owned());
        } else if let Some(branch) = record.strip_prefix(b"branch ") {
            let branch = branch.strip_prefix(b"refs/heads/").unwrap_or(branch);
            worktree.branch = Some(String::from_utf8_lossy(branch).into_owned());
        } else if record == b"bare" {
            worktree.bare = true;
        } else if record.starts_with(b"prunable") {
            worktree.prunable = true;
        }
    }
    list.extend(current);
    Ok(list)
}

fn absolute_path(bytes: &[u8]) -> io::Result<PathBuf> {
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt as _;
        PathBuf::from(OsStr::from_bytes(bytes))
    };
    #[cfg(not(unix))]
    let path = PathBuf::from(std::str::from_utf8(bytes).map_err(|_| checkout::invalid())?);
    if !path.is_absolute() {
        return Err(checkout::invalid());
    }
    Ok(path)
}

pub(super) fn folder_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn count_refresh() -> Duration {
    // Lets a test age a count without waiting for it.
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var_os("HERDR_TEST_COUNT_REFRESH_MS")
        .and_then(|value| value.to_str()?.parse::<u64>().ok())
    {
        return Duration::from_millis(ms);
    }
    COUNT_REFRESH
}

pub(super) fn limit() -> usize {
    // Lets a test reach the cap with a handful of worktrees.
    #[cfg(debug_assertions)]
    if let Some(limit) = std::env::var_os("HERDR_TEST_CHECKOUTS_LIMIT")
        .and_then(|value| value.to_str()?.parse::<usize>().ok())
    {
        return limit.clamp(1, CHECKOUT_LIMIT);
    }
    CHECKOUT_LIMIT
}

struct Job {
    repo: Repository,
    kept: Option<Ready>,
    flight: Option<Arc<super::git_lane::Flight>>,
}

struct Prepared {
    listing: Arc<Listing>,
    table: Arc<PaneFiles>,
    reach: Reach,
    jobs: Vec<Job>,
    work: HashSet<PathBuf>,
    changed: Vec<PathBuf>,
    judged_at: Instant,
    cut: usize,
}

fn prepare(
    lane: &Lane,
    context: Context,
    listing: Arc<Listing>,
    access: Arc<OpenState>,
) -> Result<Prepared, PrepareError> {
    if context.reach.changing() {
        return Err(PrepareError::Pending);
    }
    let table = context
        .table
        .upgrade()
        .filter(|table| !table.is_retired())
        .ok_or(PrepareError::Error("pane_not_found"))?;
    let policy = listing.policy.get().ok_or(PrepareError::Pending)?;
    let judged_at = Instant::now();
    let cwd = context.working_folder();
    let family = resolve_family(&context, &policy.policy);
    let written = context.written.view(&listing);
    if written.incomplete {
        return Err(PrepareError::Pending);
    }
    let mut reach = independent_reach(
        cwd.as_deref(),
        &family,
        &policy.policy,
        written.repos().into_iter().map(|candidate| candidate.repo),
    );
    let cut = walk_named_reach(&mut reach, &table, &policy.policy, None, true);
    let (work, changed) = super::work::marks_for_checkouts(
        family,
        &reach,
        &written,
        &table,
        &policy.policy,
        &listing,
        lane,
    );
    let jobs = reach
        .repositories
        .iter()
        .cloned()
        .map(|repo| {
            let submission = lane.submit(Work {
                checkout_id: checkout_id(&repo.root),
                query: Query::Worktrees(Stamp::read(&repo)),
                repo: repo.clone(),
                listing: listing.clone(),
                owner: context.table.clone(),
                access: access.clone(),
            });
            let (kept, flight) = submission.map_or((None, None), |submission| {
                (submission.kept, submission.flight)
            });
            Job { repo, kept, flight }
        })
        .collect();
    Ok(Prepared {
        listing,
        table,
        reach,
        jobs,
        work,
        changed,
        judged_at,
        cut,
    })
}

struct Row {
    entry: CheckoutEntry,
    repo: Repository,
    order: (bool, String, PathBuf, bool, bool, String, PathBuf),
}

pub(in crate::api) fn handle_checkouts(
    id: String,
    params: PaneCheckoutsParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    let deadline = Instant::now() + HOLD;
    let listing = shared.current();
    if !listing.config.enabled {
        return failure(id, "named_files_off");
    }
    let resolve = shared
        .changes
        .pane_request(&id, &params.pane_id, api_tx, &listing, deadline);
    let resolver = {
        let lane = shared.changes.clone();
        let access = shared.access.clone();
        move |context: Context, listing: Arc<Listing>| prepare(&lane, context, listing, access)
    };
    let Some(receiver) = resolve.resolve(resolver) else {
        return failure(id, "changes_busy");
    };
    let prepared = match receiver.recv_timeout(remaining(deadline)) {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(PrepareError::Api(response))) => return response,
        Ok(Err(PrepareError::Error(code))) => return failure(id, code),
        Ok(Err(_)) | Err(_) => return not_known(id),
    };
    let lists: Vec<_> = prepared
        .jobs
        .iter()
        .map(|job| {
            job.kept.clone().map(|ready| (ready, true)).or_else(|| {
                let flight = job.flight.as_ref()?;
                flight.wait(remaining(deadline)).map(|ready| (ready, false))
            })
        })
        .collect();
    if prepared.table.is_retired() {
        return failure(id, "pane_not_found");
    }
    let current = shared.current();
    if !current.config.enabled {
        return failure(id, "named_files_off");
    }
    if !Arc::ptr_eq(&current, &listing) {
        return not_known(id);
    }
    let listing = prepared.listing.clone();
    let Some(policy) = listing.policy.get() else {
        return not_known(id);
    };
    let mut age = 0;
    let mut took = 0;
    let checks = super::repository::Checks::until(deadline);
    let mut rows = Vec::new();
    for (job, list) in prepared.jobs.iter().zip(&lists) {
        let Some((ready, cached)) = list else {
            return not_known(id);
        };
        let worktrees = match ready.answer.as_ref() {
            Answer::Worktrees(worktrees) => worktrees,
            // A repository the lane's check refuses, or whose worktrees git
            // could not list, has no checkout in the answer.
            Answer::RepositoryRefused | Answer::GitFailed(_) => continue,
            _ => return not_known(id),
        };
        if *cached {
            age = age.max(ms(ready.finished.elapsed()));
        } else {
            took += worktrees.took_ms;
        }
        // A repository whose main checkout the rule refuses is left out
        // whole: its name and place are that checkout's.
        let Some(main_root) = super::named_commits::main_root(&job.repo, &policy.policy) else {
            continue;
        };
        let own_repo = prepared
            .reach
            .own
            .as_ref()
            .is_some_and(|own| own.common_dir == job.repo.common_dir);
        for worktree in &worktrees.checkouts {
            // Git lists a submodule's Git directory in place of its root.
            let listed = if worktree.main {
                &main_root
            } else {
                &worktree.root
            };
            let Ok(repo) = may_give(listed, &policy.policy) else {
                continue;
            };
            let root = repo.root.clone();
            if repo.common_dir != job.repo.common_dir {
                continue;
            }
            let own = prepared
                .reach
                .own
                .as_ref()
                .is_some_and(|own| own.root == root);
            let name = folder_name(&root);
            let entry = worktrees.entry(worktree, &repo, &main_root, own);
            rows.push(Row {
                order: (
                    !own_repo,
                    entry.repo.clone(),
                    main_root.clone(),
                    !own,
                    !worktree.main,
                    name.clone(),
                    root.clone(),
                ),
                entry,
                repo,
            });
        }
    }
    rows.sort_by(|left, right| left.order.cmp(&right.order));
    let more = rows.len().saturating_sub(limit());
    rows.truncate(limit());
    super::tree::remember_reach(
        &prepared.table,
        &policy,
        super::tree::ReachJudgment {
            source: super::tree::Judgment::Checkouts,
            at: prepared.judged_at,
            named_at: Some(prepared.judged_at),
            reach: &prepared.reach,
            changed: prepared.changed,
        },
        rows.iter().map(|row| {
            (
                row.repo.root.clone(),
                crate::api::schema::ChangeCheckout {
                    id: row.entry.id.clone(),
                    name: row.entry.name.clone(),
                    branch: row.entry.branch.clone(),
                    default_branch: row.entry.default_branch.clone(),
                    on_default: row.entry.on_default,
                },
            )
        }),
    );
    let refresh_after = count_refresh();
    // One pass: a count's age is judged as of the moment the pass started,
    // so a count made or failed since then is not started again in it. A
    // pass whose client stopped asking for longer than the age is forgotten.
    let now = Instant::now();
    let as_of = match prepared
        .table
        .count_fill
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .0
    {
        Some((started, asked)) if now.duration_since(asked) <= refresh_after => started,
        _ => now,
    };
    // The rows to count again: those with no count first, then the oldest.
    let mut wanted = Vec::new();
    for (at, row) in rows.iter_mut().enumerate() {
        let kept = shared.changes.kept_count(&row.repo, &listing);
        let old = |ready: &Ready| as_of.saturating_duration_since(ready.finished) >= refresh_after;
        match kept.as_ref().map(|ready| (ready, ready.answer.as_ref())) {
            Some((ready, Answer::Listed(report))) => {
                row.entry.total = Some(report.total);
                row.entry.hidden = Some(report.hidden);
                row.entry.work = prepared.work.contains(&row.repo.root);
                if old(ready) {
                    wanted.push((Some(ready.finished), at));
                }
            }
            // A count that failed keeps its total left out, and is tried
            // again only once it is as old as a count that is refreshed.
            Some((ready, Answer::GitFailed(_) | Answer::RepositoryRefused)) => {
                row.entry.work =
                    ready.work_header.is_some() && prepared.work.contains(&row.repo.root);
                if old(ready) {
                    wanted.push((Some(ready.finished), at));
                }
            }
            _ => wanted.push((None, at)),
        }
    }
    wanted.sort_unstable();
    let partial = checks.incomplete() || !wanted.is_empty();
    // The pass ends with the reply that finds nothing to count.
    prepared
        .table
        .count_fill
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .0 = partial.then_some((as_of, now));
    for (_, at) in wanted {
        let row = &rows[at];
        // Never waited for: the count is worked out behind the reply, and
        // the client asks again while one is outstanding.
        let _ = shared.changes.submit_spare(
            Work {
                checkout_id: row.entry.id.clone(),
                repo: row.repo.clone(),
                query: Query::List { count_only: true },
                listing: listing.clone(),
                owner: Arc::downgrade(&prepared.table),
                access: shared.access.clone(),
            },
            COUNT_RESERVE,
        );
    }
    let given: Vec<_> = rows.iter().map(|row| Grant::given(&row.repo)).collect();
    prepared
        .table
        .checkouts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .grant(&given);
    reply(
        id,
        ResponseResult::PaneCheckouts(PaneCheckouts {
            checkouts: Some(rows.into_iter().map(|row| row.entry).collect()),
            more: Some(more),
            cut: (prepared.cut > 0).then_some(prepared.cut),
            partial,
            age_ms: age,
            took_ms: took,
            retry_ms: partial.then_some(RETRY_MS),
        }),
    )
}

fn not_known(id: String) -> String {
    reply(
        id,
        ResponseResult::PaneCheckouts(PaneCheckouts {
            checkouts: None,
            more: None,
            cut: None,
            partial: true,
            age_ms: 0,
            took_ms: 0,
            retry_ms: Some(RETRY_MS),
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktree_records_keep_paths_heads_branches_and_skip_bare_ones() {
        let head = "1".repeat(40);
        let zero = "0".repeat(40);
        // Git for Windows prints a drive and forward slashes.
        let drive = if cfg!(windows) { "C:" } else { "" };
        let bytes = format!(
            "worktree {drive}/repo\0bare\0\0worktree {drive}/a b\0HEAD {head}\0branch refs/heads/feat/x\0\0\
             worktree {drive}/c\0HEAD {head}\0detached\0locked because\0\0\
             worktree {drive}/d\0HEAD {zero}\0branch refs/heads/new\0prunable gitdir file points nowhere\0\0"
        );
        let listed = parse_worktrees(bytes.as_bytes()).unwrap();
        assert_eq!(listed.len(), 4);
        assert!(listed[0].bare);
        assert_eq!(listed[1].path, PathBuf::from(format!("{drive}/a b")));
        assert_eq!(listed[1].head.as_deref(), Some(head.as_str()));
        assert_eq!(listed[1].branch.as_deref(), Some("feat/x"));
        assert_eq!(listed[2].branch, None);
        assert!(!listed[2].prunable);
        assert_eq!(listed[3].head, None);
        assert!(listed[3].prunable);
        assert!(parse_worktrees(b"worktree relative\0\0").is_err());
        assert!(parse_worktrees(b"HEAD x\0\0").is_err());
    }

    #[test]
    fn only_a_plain_branch_name_becomes_a_ref_pattern() {
        for branch in ["main", "feat/x", "release-1.2"] {
            assert!(plain_branch(branch), "{branch}");
        }
        for branch in [
            "", "-x", "a/../b", "/abs", "ma*", "a b", "x\n", "a\\b", "[ab]",
        ] {
            assert!(!plain_branch(branch), "{branch:?}");
        }
    }

    #[test]
    fn grants_are_bounded_and_spare_the_ids_just_given() {
        let mut grants = Grants::default();
        let batch = |range: std::ops::Range<usize>| -> Vec<Grant> {
            range
                .map(|n| Grant {
                    id: format!("c_{n}"),
                    root: PathBuf::from(format!("/r{n}")),
                    main: None,
                })
                .collect()
        };
        grants.grant(&batch(0..GRANTS_PER_PANE));
        let newest = batch(GRANTS_PER_PANE..GRANTS_PER_PANE + 3);
        grants.grant(&newest);
        assert_eq!(grants.roots.len(), GRANTS_PER_PANE);
        assert!(grants.root("c_0").is_none() && grants.root("c_2").is_none());
        assert_eq!(grants.root("c_3"), Some(PathBuf::from("/r3")));
        for Grant { id, root, .. } in &newest {
            assert_eq!(grants.root(id).as_ref(), Some(root));
        }
        // A batch larger than the bound keeps every id it gave.
        let big = batch(1000..1000 + GRANTS_PER_PANE + 5);
        grants.grant(&big);
        assert!(big.iter().all(|grant| grants.root(&grant.id).is_some()));
    }
}
