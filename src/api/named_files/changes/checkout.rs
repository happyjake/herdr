use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Instant;

use crate::api::schema::{ChangeCheckout, ChangeHunks, ChangeKind, ChangeOpenResult};
use crate::platform::named_file;

use super::super::{open::OpenState, policy::Policy, Listing, PaneFiles};
use super::git_lane::{path_from_git, Command, Git};
use super::repository::Repository;
use super::search::{find, history, index};
use super::{checkouts, commit_files, commits, named_commits, past};

mod fingerprint;
mod hunks;
mod patch;
pub(super) mod snapshot;

use fingerprint::{working_ids, Delta, WORKING_SIZE_LIMIT};
use snapshot::{ComparisonStamp, ConversionStamp, HunkInputs, WorkingStamp};

const FILE_LIMIT: usize = 500;
const SUBMODULE: &[u8] = b"160000";
const EMPTY_SHA1_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const EMPTY_SHA256_TREE: &str = "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";

type Paths<T> = HashMap<PathBuf, T>;

pub(super) fn committed_hash(
    target: &Target,
    old_mode: &str,
    new_mode: &str,
    old: Option<&str>,
    new: Option<&str>,
) -> String {
    fingerprint::change_hash(
        target,
        &[
            old_mode.as_bytes(),
            new_mode.as_bytes(),
            old.unwrap_or_default().as_bytes(),
            new.unwrap_or_default().as_bytes(),
        ],
    )
}

pub(super) use hunks::committed as committed_hunks;
pub(super) use patch::committed as committed_patch;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Query {
    List {
        count_only: bool,
    },
    WorkList {
        count_only: bool,
    },
    Open(PathBuf),
    Hunks(PathBuf),
    Index(index::Stamp),
    WorkSearch(super::search::work::RankJob),
    Together {
        path: PathBuf,
        head: history::Head,
    },
    /// Learns the checkout's facts when none are held that are still valid.
    Identify,
    /// The worktrees of the checkout's repository with their branches, the
    /// default branch and how far each is ahead of it; kept while the files
    /// they were read from hold.
    Worktrees(Option<checkouts::Stamp>),
    /// The newest commits of the default branch, kept while its tip holds.
    Landed {
        branch: String,
        tip: history::Head,
    },
    /// What a commit card still needs.
    Card(Box<commits::CardQuery>),
    NamedBatch {
        words: Vec<String>,
        deadline: Instant,
    },
    CommitFiles {
        oid: String,
        stamp: Option<commits::ObjectStamp>,
    },
    CommitBlob(Box<commit_files::BlobQuery>),
    CommitFilePatch(Box<commit_files::PatchQuery>),
    /// The commit that last changed one line of the working file.
    Line(Box<past::LineQuery>),
    /// The commits that changed one file, kept while HEAD and the default
    /// branch's tip hold.
    FileLog(Box<past::FileLogQuery>),
    /// What one commit did to one file, against its first parent.
    CommitPatch(Box<past::CommitPatchQuery>),
    /// The lines of the checkout's tracked files that hold a name.
    Find(Box<find::FindQuery>),
}

impl Query {
    pub(super) fn count_only(&self) -> bool {
        matches!(
            self,
            Self::List { count_only: true } | Self::WorkList { count_only: true }
        )
    }

    pub(super) fn is_list(&self) -> bool {
        matches!(self, Self::List { .. } | Self::WorkList { .. })
    }
    pub(super) fn replaces_kind(&self) -> bool {
        matches!(
            self,
            Self::Open(_)
                | Self::Hunks(_)
                | Self::Index(_)
                | Self::Worktrees(_)
                | Self::Landed { .. }
        )
    }

    pub(super) fn is_catalog(&self) -> bool {
        matches!(
            self,
            Self::Index(_)
                | Self::Together { .. }
                | Self::Identify
                | Self::Worktrees(_)
                | Self::Landed { .. }
                | Self::Card(_)
                | Self::NamedBatch { .. }
                | Self::CommitFiles { .. }
                | Self::CommitBlob(_)
                | Self::CommitFilePatch(_)
                | Self::Line(_)
                | Self::FileLog(_)
                | Self::CommitPatch(_)
                | Self::Find(_)
        )
    }

    /// True for the kinds where a pane's newest question stops its older
    /// ones, and only its own.
    pub(super) fn newest_of_pane_wins(&self) -> bool {
        matches!(
            self,
            Self::Line(_) | Self::FileLog(_) | Self::CommitPatch(_) | Self::Find(_)
        )
    }

    /// How many answers of this kind a checkout keeps, oldest out first.
    pub(super) fn kept_bound(&self) -> Option<usize> {
        match self {
            Self::Line(_) => Some(32),
            Self::FileLog(_) | Self::CommitPatch(_) => Some(16),
            Self::CommitFiles { .. } | Self::CommitFilePatch(_) => Some(16),
            Self::Find(_) => Some(4),
            _ => None,
        }
    }

    pub(super) fn path(&self) -> Option<&Path> {
        match self {
            Self::Open(path) | Self::Hunks(path) => Some(path),
            _ => None,
        }
    }

    pub(super) fn same_kind(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }

    pub(super) fn immutable_file(&self) -> bool {
        matches!(
            self,
            Self::CommitFiles { .. } | Self::CommitBlob(_) | Self::CommitFilePatch(_)
        )
    }

    pub(super) fn covers(&self, other: &Self) -> bool {
        self == other
            || matches!(
                (self, other),
                (
                    Self::List { count_only: false },
                    Self::List { count_only: true }
                ) | (Self::List { .. } | Self::WorkList { .. }, Self::Identify)
                    | (
                        Self::WorkList { count_only: false },
                        Self::WorkList { count_only: true }
                    )
            )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub(super) path: PathBuf,
    pub(super) from: Option<PathBuf>,
    pub(super) kind: ChangeKind,
    pub(super) untracked: bool,
}

impl Target {
    pub(super) fn allowed(&self, root: &Path, policy: &Policy) -> bool {
        self.allowed_at(root, policy, false)
    }

    pub(super) fn allowed_in_commit(&self, root: &Path, policy: &Policy) -> bool {
        self.allowed_at(root, policy, true)
    }

    fn allowed_at(&self, root: &Path, policy: &Policy, commit: bool) -> bool {
        let submodule = self.kind == ChangeKind::Submodule;
        let allows = |path: &Path| allowed_path(policy, &root.join(path), submodule, commit);
        allows(&self.path) && self.from.as_deref().is_none_or(allows)
    }

    fn diff_args<'a>(&'a self, base: &'a str) -> Vec<&'a OsStr> {
        let mut args = vec![OsStr::new(base), OsStr::new("--")];
        args.extend(self.from.as_deref().map(Path::as_os_str));
        args.push(self.path.as_os_str());
        args
    }
}

#[derive(Clone)]
pub(super) struct Work {
    pub(super) repo: Repository,
    pub(super) query: Query,
    pub(super) listing: Arc<Listing>,
    pub(super) checkout_id: String,
    pub(super) owner: Weak<PaneFiles>,
    pub(super) access: Arc<OpenState>,
}

pub(super) enum Answer {
    Listed(Box<Report>),
    Opened {
        result: Box<ChangeOpenResult>,
        target: Target,
        observed_version: Option<String>,
        comparison: Option<ComparisonStamp>,
        inputs: Option<HunkInputs>,
    },
    Marked {
        result: Box<ChangeHunks>,
        target: Target,
        symbolic_link: bool,
        observed_version: Option<String>,
        comparison: Option<ComparisonStamp>,
        inputs: Option<HunkInputs>,
    },
    Indexed(Box<index::Index>),
    Ranked(Box<super::search::work::Ranked>),
    History(Box<history::History>),
    Identified(Box<ChangeCheckout>),
    Worktrees(Box<checkouts::Worktrees>),
    Landed(Box<commits::Landed>),
    Card(Box<commits::CardParts>),
    NamedBatch(Box<named_commits::Batch>),
    CommitFiles(Arc<commit_files::Files>),
    CommitBytes(Arc<commit_files::Bytes>),
    CommitFilePatch(Box<commit_files::Diff>),
    Blamed(Box<past::Blamed>),
    FileLog(Box<past::FileLog>),
    CommitPatch(Box<past::CommitPatch>),
    Found(Box<find::Found>),
    CommitGone,
    GitFailed(u64),
    Refused,
    RepositoryRefused,
    Gone,
    ChangeGone {
        observed_version: Option<String>,
        comparison: Option<ComparisonStamp>,
        inputs: Option<HunkInputs>,
    },
    Superseded,
}

impl Answer {
    pub(super) fn change_hash(&self) -> Option<&str> {
        match self {
            Self::Opened { result, .. } => match result.as_ref() {
                ChangeOpenResult::Ready { hash, .. } => Some(hash),
                ChangeOpenResult::Pending { .. } => None,
            },
            Self::Marked { result, .. } => Some(&result.hash),
            _ => None,
        }
    }
}

pub(super) struct Report {
    pub(super) checkout: ChangeCheckout,
    pub(super) rows: Vec<Row>,
    pub(super) total: usize,
    pub(super) hidden: usize,
    pub(super) took_ms: u64,
    pub(super) work_paths: Vec<PathBuf>,
    pub(super) changed_ms: Option<u64>,
    base: String,
    comparison: Option<ComparisonStamp>,
    conversion: Option<ConversionStamp>,
}

pub(super) struct Row {
    pub(super) target: Target,
    pub(super) counts: Option<(u64, u64)>,
    pub(super) binary: bool,
    pub(super) uncommitted: bool,
    pub(super) hash: Option<String>,
    delta: Option<Delta>,
    working: Option<WorkingStamp>,
}

impl Work {
    pub(super) fn covers(&self, other: &Self) -> bool {
        self.repo == other.repo
            && Arc::ptr_eq(&self.listing, &other.listing)
            && self.query.covers(&other.query)
    }

    pub(super) fn run(&self, git: &Git<'_>) -> Answer {
        let start = Instant::now();
        let Some(policy) = self.listing.policy.get() else {
            return Answer::Superseded;
        };
        let policy = &policy.policy;
        let root = &self.repo.root;
        let result = match &self.query {
            Query::List { count_only } => {
                self.describe(git, policy, *count_only, None, None)
                    .map(|mut report| {
                        report.took_ms = ms(start.elapsed());
                        Answer::Listed(Box::new(report))
                    })
            }
            Query::WorkList { count_only } => {
                let result = (|| {
                    let stamp = git
                        .reclaimed_confirmation()
                        .then(|| checkouts::Stamp::read(&self.repo))
                        .flatten();
                    let catalog = checkouts::read(git, &self.repo)?;
                    let facts = catalog.work_header(&self.repo, policy)?;
                    let ahead = facts.ahead;
                    let fallback = if let Some(checkout) = facts.checkout {
                        git.publish_work_header((
                            crate::api::schema::WorkCheckout {
                                checkout,
                                repo: facts.repo,
                            },
                            ahead,
                        ));
                        None
                    } else {
                        Some((facts.repo, ahead))
                    };
                    let saved = stamp.as_ref().map(|stamp| (stamp, &catalog));
                    let mut report = self.describe(git, policy, *count_only, fallback, saved)?;
                    if ahead.is_some_and(|count| count > 0) {
                        report.changed_ms = report
                            .changed_ms
                            .max(super::work::head_moved_ms(&self.repo));
                    }
                    report.took_ms = ms(start.elapsed());
                    Ok(Answer::Listed(Box::new(report)))
                })();
                return self.checked_answer(result, policy, start);
            }
            Query::Open(path) | Query::Hunks(path) => {
                return self.read_change(git, root, policy, path, start);
            }
            Query::Index(stamp) => index::read(self, git, *stamp),
            Query::WorkSearch(_) => unreachable!("group search uses the lane's tracked paths"),
            Query::Identify => self
                .identify(git)
                .map(|checkout| Answer::Identified(Box::new(checkout))),
            Query::Together { path, head } => history::read(git, &self.repo, path, head),
            Query::Worktrees(_) => checkouts::read(git, &self.repo)
                .map(|worktrees| Answer::Worktrees(Box::new(worktrees))),
            Query::Landed { branch, tip } => commits::landed(git, &self.repo, branch, tip),
            Query::Card(card) => commits::card(git, &self.repo, card),
            Query::NamedBatch { words, .. } => named_commits::read_batch(git, words)
                .map(|batch| Answer::NamedBatch(Box::new(batch))),
            Query::CommitFiles { oid, .. } => commit_files::read_files(git, &self.repo, oid),
            Query::CommitBlob(blob) => commit_files::read_blob(git, blob),
            Query::CommitFilePatch(patch) => commit_files::read_patch(git, &self.repo, patch),
            Query::Line(line) => past::line(self, git, policy, line),
            Query::FileLog(log) => past::file_log(git, &self.repo, log),
            Query::CommitPatch(patch) => past::commit_patch(git, &self.repo, patch),
            Query::Find(query) => find::read(git, &self.repo, policy, query, start),
        };
        self.checked_answer(result, policy, start)
    }

    fn read_change(
        &self,
        git: &Git<'_>,
        root: &Path,
        policy: &Policy,
        path: &Path,
        start: Instant,
    ) -> Answer {
        let working = root.join(path);
        let version = || self.access.working_version(policy, &working);
        let marks = matches!(self.query, Query::Hunks(_));
        // A save invalidates the diff, not the active job or its lease.
        for _ in 0..3 {
            if git.check().is_err() {
                break;
            }
            let before = version();
            let comparison = ComparisonStamp::read(&self.repo);
            let inputs = HunkInputs::read(&self.repo, path);
            let result = self.open(git, root, policy, path, marks, comparison.as_ref());
            let answer = self.checked_answer(result, policy, start);
            if matches!(answer, Answer::Refused | Answer::RepositoryRefused) {
                return answer;
            }
            let after = version();
            if before != after
                || (comparison.is_some() && ComparisonStamp::read(&self.repo) != comparison)
                || (inputs.is_some() && HunkInputs::read(&self.repo, path) != inputs)
            {
                continue;
            }
            return match answer {
                Answer::Marked {
                    mut result,
                    target,
                    symbolic_link,
                    ..
                } => {
                    if !symbolic_link && target.kind != ChangeKind::Deleted {
                        result.version = after.clone();
                    }
                    Answer::Marked {
                        result,
                        target,
                        symbolic_link,
                        observed_version: after,
                        comparison,
                        inputs,
                    }
                }
                Answer::Opened { result, target, .. } => Answer::Opened {
                    result,
                    target,
                    observed_version: after,
                    comparison,
                    inputs,
                },
                Answer::Gone => Answer::ChangeGone {
                    observed_version: after,
                    comparison,
                    inputs,
                },
                other => other,
            };
        }
        Answer::Superseded
    }

    pub(super) fn checked_answer(
        &self,
        result: io::Result<Answer>,
        policy: &Policy,
        start: Instant,
    ) -> Answer {
        match result.and_then(|answer| self.repo.recheck(policy).map(|()| answer)) {
            Ok(answer) => answer,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Answer::Superseded,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                Answer::RepositoryRefused
            }
            Err(_) => Answer::GitFailed(ms(start.elapsed())),
        }
    }

    pub(super) fn identify(&self, git: &Git<'_>) -> io::Result<ChangeCheckout> {
        let Comparison {
            status,
            default_branch,
            on_default,
            ..
        } = self.compare(git, None)?;
        Ok(self.checkout(status.branch, default_branch, on_default))
    }

    pub(super) fn identify_index(&self, git: &Git<'_>) -> io::Result<ChangeCheckout> {
        let stamp = CheckoutFactsStamp::read(&self.repo);
        let branch = index_branch(&self.repo)?;
        let default = local_default(git, &self.repo.root)?.map(|(branch, _)| branch);
        let on_default = default.is_some() && branch == default;
        let checkout = self.checkout(branch, default, on_default);
        git.publish_checkout(checkout.clone());
        if let Some(stamp) =
            stamp.filter(|stamp| CheckoutFactsStamp::read(&self.repo).as_ref() == Some(stamp))
        {
            git.learn(stamp, checkout.clone());
        }
        Ok(checkout)
    }

    /// The whole-checkout comparison. The checkout's facts it yields are
    /// published to the flight and kept by the lane with the inputs they were
    /// read from, so a search can use them for as long as those inputs hold.
    fn compare(
        &self,
        git: &Git<'_>,
        saved: Option<(&checkouts::Stamp, &checkouts::Worktrees)>,
    ) -> io::Result<Comparison> {
        let before = CheckoutFactsStamp::read(&self.repo);
        let comparison = comparison(git, &self.repo.root, &[], || {
            if let Some((stamp, catalog)) = saved {
                if checkouts::Stamp::read(&self.repo).as_ref() == Some(stamp) {
                    return Ok(catalog.default_ref.clone());
                }
            }
            local_default(git, &self.repo.root)
        })?;
        let checkout = self.checkout(
            comparison.status.branch.clone(),
            comparison.default_branch.clone(),
            comparison.on_default,
        );
        git.publish_checkout(checkout.clone());
        if let Some(stamp) =
            before.filter(|stamp| CheckoutFactsStamp::read(&self.repo).as_ref() == Some(stamp))
        {
            git.learn(stamp, checkout);
        }
        Ok(comparison)
    }

    fn checkout(
        &self,
        branch: Option<String>,
        default_branch: Option<String>,
        on_default: bool,
    ) -> ChangeCheckout {
        let root = &self.repo.root;
        ChangeCheckout {
            id: self.checkout_id.clone(),
            name: root
                .file_name()
                .unwrap_or(root.as_os_str())
                .to_string_lossy()
                .into_owned(),
            branch,
            default_branch,
            on_default,
        }
    }

    fn describe(
        &self,
        git: &Git<'_>,
        policy: &Policy,
        count_only: bool,
        fallback: Option<(String, Option<u64>)>,
        saved: Option<(&checkouts::Stamp, &checkouts::Worktrees)>,
    ) -> io::Result<Report> {
        let root = &self.repo.root;
        let before_comparison = (!count_only)
            .then(|| ComparisonStamp::read(&self.repo))
            .flatten();
        let conversion = (!count_only)
            .then(|| ConversionStamp::read(&self.repo))
            .flatten();
        let Comparison {
            status,
            default_branch,
            on_default,
            base,
        } = self.compare(git, saved)?;
        let mut report = Report {
            checkout: self.checkout(status.branch.clone(), default_branch, on_default),
            rows: Vec::new(),
            total: 0,
            hidden: 0,
            took_ms: 0,
            work_paths: Vec::new(),
            changed_ms: None,
            base: base.clone(),
            comparison: None,
            conversion,
        };
        if let Some((repo, ahead)) = fallback {
            let checkout = report.checkout.clone();
            let ahead = checkout
                .default_branch
                .as_ref()
                .and(if checkout.on_default { Some(0) } else { ahead });
            git.publish_work_header((crate::api::schema::WorkCheckout { checkout, repo }, ahead));
        }
        let mut rows = raw(
            git,
            root,
            &base,
            Command::Raw {
                counts: !count_only,
            },
        )?;
        resolve_stat_mismatches(git, root, policy, &base, &status, &mut rows)?;
        for path in status.untracked {
            rows.entry(path.clone()).or_insert_with(|| Row {
                target: Target {
                    path,
                    from: None,
                    kind: ChangeKind::New,
                    untracked: true,
                },
                counts: None,
                binary: false,
                uncommitted: true,
                hash: None,
                delta: None,
                working: None,
            });
        }
        let mut rows: Vec<_> = rows.into_values().collect();
        rows.sort_unstable_by(|left, right| {
            left.target
                .path
                .as_os_str()
                .cmp(right.target.path.as_os_str())
        });
        for mut row in rows {
            git.check()?;
            if !row.target.allowed(root, policy) {
                report.hidden += 1;
                continue;
            }
            report.total += 1;
            row.uncommitted |= status.dirty.contains(&row.target.path)
                || row
                    .target
                    .from
                    .as_ref()
                    .is_some_and(|from| status.dirty.contains(from));
            report.work_paths.push(row.target.path.clone());
            if matches!(self.query, Query::WorkList { .. })
                && report.total <= 200
                && row.uncommitted
            {
                let path = root.join(&row.target.path);
                let modified = path
                    .symlink_metadata()
                    .ok()
                    .and_then(|metadata| metadata.modified().ok());
                report.changed_ms = report
                    .changed_ms
                    .max(modified.and_then(super::work::epoch_ms));
            }
            if count_only || report.rows.len() >= FILE_LIMIT {
                continue;
            }
            if row.target.untracked {
                match patch::untracked_summary(git, root, &row.target) {
                    Ok((binary, counts, hash)) => {
                        row.binary = binary;
                        row.counts = counts;
                        row.hash = hash;
                    }
                    Err(_) => git.check()?,
                }
            }
            report.rows.push(row);
        }
        if !count_only {
            let previous = git
                .full_list()
                .filter(|list| report.conversion.is_some() && list.conversion == report.conversion);
            hash_tracked_rows(git, root, policy, &base, &mut report.rows, previous)?;
            if report.conversion.is_some() && ConversionStamp::read(&self.repo) != report.conversion
            {
                report.conversion = None;
            }
            if before_comparison.is_some() && ComparisonStamp::read(&self.repo) == before_comparison
            {
                report.comparison = before_comparison;
            }
        }
        Ok(report)
    }

    fn open(
        &self,
        git: &Git<'_>,
        root: &Path,
        policy: &Policy,
        path: &Path,
        marks: bool,
        snapshot: Option<&ComparisonStamp>,
    ) -> io::Result<Answer> {
        if !allowed(policy, &root.join(path), true) {
            return Ok(Answer::Refused);
        }
        if let Some(snapshot) = snapshot {
            if let Some(list) = git
                .full_list()
                .filter(|list| list.comparison.as_ref() == Some(snapshot))
            {
                if let Some(row) = list.rows.iter().find(|row| row.target.path == path) {
                    if let Some(answer) = self.tap_listed(git, root, policy, list, row, marks)? {
                        return Ok(answer);
                    }
                }
            }
        }
        let comparison = comparison(git, root, &[OsStr::new("--"), path.as_os_str()], || {
            local_default(git, root)
        })?;
        // Git needs both sides in its input to recognize a rename and name its source.
        let mut current = raw(git, root, &comparison.base, Command::Raw { counts: false })?;
        if let Some(row) = current.remove(path) {
            current.clear();
            current.insert(path.to_path_buf(), row);
            resolve_stat_mismatches(
                git,
                root,
                policy,
                &comparison.base,
                &comparison.status,
                &mut current,
            )?;
        }
        if let Some(row) = current.remove(path) {
            let target = row.target;
            if !target.allowed(root, policy) {
                return Ok(Answer::Refused);
            }
            let delta = row.delta.as_ref().ok_or_else(invalid)?;
            let answer = if marks && target.kind != ChangeKind::Submodule {
                hunks::tracked(git, root, &target, &comparison.base, delta, false)?
                    .map_or(Answer::Gone, |result| {
                        marked(target.clone(), result, delta.symbolic_link())
                    })
            } else {
                patch::tracked(git, root, &target, &comparison.base, delta, false)?
                    .map_or(Answer::Gone, |result| {
                        rendered(target.clone(), result, marks, delta.symbolic_link())
                    })
            };
            return Ok(if target.allowed(root, policy) {
                answer
            } else {
                Answer::Refused
            });
        }
        if !comparison.status.untracked.contains(path) {
            return Ok(Answer::Gone);
        }
        let target = Target {
            path: path.to_path_buf(),
            from: None,
            kind: ChangeKind::New,
            untracked: true,
        };
        if !target.allowed(root, policy) {
            return Ok(Answer::Refused);
        }
        match patch::untracked_open(git, root, &target, !marks) {
            Ok((patch, symbolic_link)) if target.allowed(root, policy) => {
                Ok(rendered(target, patch, marks, symbolic_link))
            }
            Ok(_) => Ok(Answer::Refused),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Answer::Gone),
            Err(_) if !target.allowed(root, policy) => Ok(Answer::Refused),
            Err(_) => Ok(Answer::Superseded),
        }
    }

    fn tap_listed(
        &self,
        git: &Git<'_>,
        root: &Path,
        policy: &Policy,
        list: &Report,
        row: &Row,
        marks: bool,
    ) -> io::Result<Option<Answer>> {
        let target = &row.target;
        let Some(delta) = row.delta.as_ref() else {
            return Ok(None);
        };
        if !matches!(target.kind, ChangeKind::Edited | ChangeKind::Renamed)
            || delta.needs_content_id()
            || delta.old_id == delta.new_id
            || delta.old_mode != delta.new_mode
            || (row.working.is_some() && WorkingStamp::read(root, &target.path) != row.working)
        {
            return Ok(None);
        }
        if !target.allowed(root, policy) {
            return Ok(Some(Answer::Refused));
        }
        if let Some(from) = &target.from {
            if !matches!(root.join(from).symlink_metadata(), Err(error) if error.kind() == io::ErrorKind::NotFound)
                || root.join(&target.path).symlink_metadata().is_err()
            {
                return Ok(None);
            }
        }
        let result = if marks {
            hunks::tracked(git, root, target, &list.base, delta, true)?
                .map(|result| marked(target.clone(), result, delta.symbolic_link()))
        } else {
            patch::tracked(git, root, target, &list.base, delta, true)?
                .map(|result| rendered(target.clone(), result, false, false))
        };
        if !target.allowed(root, policy) {
            return Ok(Some(Answer::Refused));
        }
        if result.is_some() && ComparisonStamp::read(&self.repo) != list.comparison {
            return Ok(None);
        }
        Ok(result)
    }
}

pub(super) fn index_branch(repo: &Repository) -> io::Result<Option<String>> {
    let path = repo.git_dir.join("HEAD");
    let contents = if path.symlink_metadata()?.is_symlink() {
        named_file::read_link(&path)?
    } else {
        super::repository::read_metadata(&path).map_err(|e| e.metadata_error())?
    };
    let reference = trim(&contents);
    Ok(reference
        .strip_prefix(b"ref: ")
        .unwrap_or(reference)
        .strip_prefix(b"refs/heads/")
        .map(|branch| String::from_utf8_lossy(branch).into_owned()))
}

fn marked(target: Target, result: ChangeHunks, symbolic_link: bool) -> Answer {
    Answer::Marked {
        result: Box::new(result),
        target,
        symbolic_link,
        observed_version: None,
        comparison: None,
        inputs: None,
    }
}

fn rendered(target: Target, result: ChangeOpenResult, marks: bool, symbolic_link: bool) -> Answer {
    if marks {
        hunks::from_patch(&target, result, symbolic_link)
            .map_or(Answer::Gone, |result| marked(target, result, symbolic_link))
    } else {
        Answer::Opened {
            result: Box::new(result),
            target,
            observed_version: None,
            comparison: None,
            inputs: None,
        }
    }
}

fn hash_tracked_rows(
    git: &Git<'_>,
    root: &Path,
    policy: &Policy,
    base: &str,
    rows: &mut [Row],
    previous: Option<&Report>,
) -> io::Result<()> {
    // Raw records already contain the index object id for staged or
    // committed contents. A zero worktree id needs a diff with full index
    // headers, which is batched over the allowed paths in the reply.
    let mut working = Vec::new();
    for row in rows.iter_mut() {
        let Some(delta) = &mut row.delta else {
            continue;
        };
        if row.target.kind == ChangeKind::Submodule {
            continue;
        }
        if row.target.kind != ChangeKind::Deleted
            && !root
                .join(&row.target.path)
                .symlink_metadata()
                .is_ok_and(|metadata| metadata.len() <= WORKING_SIZE_LIMIT)
        {
            continue;
        }
        if row.target.kind == ChangeKind::New {
            let stamp = WorkingStamp::read(root, &row.target.path);
            row.hash = stamp.as_ref().and_then(|stamp| {
                previous?
                    .rows
                    .iter()
                    .find(|old| {
                        old.target.kind == ChangeKind::New
                            && old.target.path == row.target.path
                            && old.working.as_ref() == Some(stamp)
                            && old
                                .delta
                                .as_ref()
                                .is_some_and(|old| old.new_mode == delta.new_mode)
                    })?
                    .hash
                    .clone()
            });
            if row.hash.is_none() {
                match patch::added_file_hash(git, root, &row.target, &delta.new_mode) {
                    Ok(hash) => row.hash = Some(hash),
                    Err(_) => git.check()?,
                }
            }
            if row.hash.is_some()
                && stamp.is_some()
                && WorkingStamp::read(root, &row.target.path) == stamp
            {
                row.working = stamp;
            }
            continue;
        }
        if delta.needs_content_id() {
            let stamp = WorkingStamp::read(root, &row.target.path);
            if let Some(id) = stamp.as_ref().and_then(|stamp| {
                previous?
                    .rows
                    .iter()
                    .find(|old| {
                        old.target.path == row.target.path && old.working.as_ref() == Some(stamp)
                    })?
                    .delta
                    .as_ref()
                    .map(|delta| &delta.new_id)
            }) {
                delta.new_id.clone_from(id);
                row.hash = Some(delta.hash(&row.target, None));
                row.working = stamp;
                continue;
            }
            row.working = stamp;
            working.push(row);
        } else {
            row.hash = Some(delta.hash(&row.target, None));
        }
    }
    let ids = working_ids(
        git,
        root,
        base,
        working.iter().map(|row| row.target.path.as_path()),
    )?;
    for row in working {
        if let (Some(delta), Some(id)) = (&mut row.delta, ids.get(&row.target.path)) {
            if row.target.allowed(root, policy) {
                delta.new_id.clone_from(id);
                row.hash = Some(delta.hash(&row.target, None));
                if row.working.is_some()
                    && WorkingStamp::read(root, &row.target.path) != row.working
                {
                    row.working = None;
                }
            }
        }
    }
    Ok(())
}

/// The inputs a checkout's facts are read from: the comparison stamp (HEAD,
/// config, refs) when it has a witness for the ref store, else the index
/// file, as the kept list of tracked paths is.
#[derive(Clone, PartialEq, Eq)]
pub(super) enum CheckoutFactsStamp {
    Comparison(ComparisonStamp),
    Index(index::Stamp),
}

impl CheckoutFactsStamp {
    pub(super) fn read(repo: &Repository) -> Option<Self> {
        match ComparisonStamp::read(repo) {
            Some(stamp) => Some(Self::Comparison(stamp)),
            None => index::Stamp::read(repo).ok().map(Self::Index),
        }
    }
}

struct Comparison {
    status: Status,
    default_branch: Option<String>,
    on_default: bool,
    base: String,
}

fn comparison(
    git: &Git<'_>,
    root: &Path,
    status_paths: &[&OsStr],
    default: impl FnOnce() -> io::Result<Option<(String, String)>>,
) -> io::Result<Comparison> {
    let excludes = excludes(git, root)?;
    let status = status(git, root, status_paths, excludes.as_deref())?;
    let default = default()?;
    let on_default = default
        .as_ref()
        .is_some_and(|(branch, _)| Some(branch) == status.branch.as_ref());
    let base = match (&status.head, &default) {
        (Some(head), Some((_, tip))) if !on_default && head != tip => {
            let output = git.output(
                root,
                Command::MergeBase,
                &[OsStr::new(head), OsStr::new(tip)],
                None,
            )?;
            oid(output.as_deref().ok_or_else(invalid)?)?.to_owned()
        }
        (Some(head), _) => head.clone(),
        (None, _) => {
            let format = required(git, root, Command::ObjectFormat, &[], None)?;
            match trim(&format) {
                b"sha1" => EMPTY_SHA1_TREE.to_owned(),
                b"sha256" => EMPTY_SHA256_TREE.to_owned(),
                _ => return Err(invalid()),
            }
        }
    };
    Ok(Comparison {
        status,
        default_branch: default.map(|(branch, _)| branch),
        on_default,
        base,
    })
}

#[derive(Default)]
struct Status {
    branch: Option<String>,
    head: Option<String>,
    dirty: HashSet<PathBuf>,
    untracked: HashSet<PathBuf>,
    indexed: Paths<IndexedStatus>,
}

struct IndexedStatus {
    matches_worktree: bool,
    id: String,
}

fn status(
    git: &Git<'_>,
    root: &Path,
    args: &[&OsStr],
    excludes: Option<&OsStr>,
) -> io::Result<Status> {
    let output = required(git, root, Command::Status, args, excludes)?;
    let mut status = Status::default();
    let mut records = nul_records(&output);
    while let Some(record) = records.next() {
        if let Some(head) = record.strip_prefix(b"# branch.oid ") {
            if head != b"(initial)" {
                status.head = Some(oid(head)?.to_owned());
            }
        } else if let Some(branch) = record.strip_prefix(b"# branch.head ") {
            if branch != b"(detached)" {
                status.branch = Some(String::from_utf8_lossy(branch).into_owned());
            }
        } else if let Some(path) = record.strip_prefix(b"? ") {
            status
                .untracked
                .insert(path_from_git(path).ok_or_else(invalid)?);
        } else if let Some(kind @ (b'1' | b'2' | b'u')) = record.first() {
            let spaces = match kind {
                b'1' => 8,
                b'2' => 9,
                _ => 10,
            };
            let fields = || record.splitn(spaces + 1, |&byte| byte == b' ');
            let path = fields()
                .nth(spaces)
                .and_then(path_from_git)
                .ok_or_else(invalid)?;
            if *kind != b'u' {
                let mut fields = fields().skip(1);
                let xy = fields.next().ok_or_else(invalid)?;
                let id = oid(fields.nth(5).ok_or_else(invalid)?)?;
                status.indexed.insert(
                    path.clone(),
                    IndexedStatus {
                        matches_worktree: xy.get(1) == Some(&b'.'),
                        id: id.to_owned(),
                    },
                );
            }
            status.dirty.insert(path);
            if *kind == b'2' {
                let original = records.next().and_then(path_from_git).ok_or_else(invalid)?;
                status.dirty.insert(original);
            }
        }
    }
    Ok(status)
}

fn raw(git: &Git<'_>, root: &Path, base: &str, command: Command) -> io::Result<Paths<Row>> {
    let args = &[OsStr::new(base), OsStr::new("--")];
    let output = required(git, root, command, args, None)?;
    let mut records = nul_records(&output);
    let mut rows = Paths::<Row>::new();
    while let Some(record) = records.next() {
        if record.starts_with(b":") {
            let mut fields = record[1..].split(|&byte| byte == b' ');
            let old_mode = fields.next().ok_or_else(invalid)?;
            let new_mode = fields.next().ok_or_else(invalid)?;
            let old_id = oid(fields.next().ok_or_else(invalid)?)?;
            let new_id = oid(fields.next().ok_or_else(invalid)?)?;
            let status = fields
                .next()
                .and_then(|field| field.first())
                .ok_or_else(invalid)?;
            let mut path = records.next().and_then(path_from_git).ok_or_else(invalid)?;
            let from = if matches!(status, b'R' | b'C') {
                let destination = records.next().and_then(path_from_git).ok_or_else(invalid)?;
                let source = std::mem::replace(&mut path, destination);
                (*status == b'R').then_some(source)
            } else {
                None
            };
            let kind = if old_mode == SUBMODULE || new_mode == SUBMODULE {
                ChangeKind::Submodule
            } else {
                match status {
                    b'A' | b'C' => ChangeKind::New,
                    b'D' => ChangeKind::Deleted,
                    b'R' => ChangeKind::Renamed,
                    _ => ChangeKind::Edited,
                }
            };
            let target = Target {
                path: path.clone(),
                from,
                kind,
                untracked: false,
            };
            rows.insert(
                path,
                Row {
                    target,
                    counts: None,
                    binary: false,
                    uncommitted: false,
                    hash: None,
                    delta: Some(Delta {
                        old_mode: String::from_utf8_lossy(old_mode).into_owned(),
                        new_mode: String::from_utf8_lossy(new_mode).into_owned(),
                        old_id: old_id.to_owned(),
                        new_id: new_id.to_owned(),
                    }),
                    working: None,
                },
            );
        } else {
            let mut fields = record.splitn(3, |&byte| byte == b'\t');
            let added = fields.next().ok_or_else(invalid)?;
            let removed = fields.next().ok_or_else(invalid)?;
            let mut path = fields.next().ok_or_else(invalid)?;
            if path.is_empty() {
                records.next().ok_or_else(invalid)?;
                path = records.next().ok_or_else(invalid)?;
            }
            let row = rows
                .get_mut(&path_from_git(path).ok_or_else(invalid)?)
                .ok_or_else(invalid)?;
            if row.target.kind != ChangeKind::Submodule {
                row.binary = added == b"-";
                if !row.binary {
                    row.counts = Some((number(added)?, number(removed)?));
                }
            }
        }
    }
    Ok(rows)
}

fn resolve_stat_mismatches(
    git: &Git<'_>,
    root: &Path,
    policy: &Policy,
    base: &str,
    status: &Status,
    rows: &mut Paths<Row>,
) -> io::Result<()> {
    let against_head = status.head.as_deref() == Some(base);
    let mut index_changes = None;
    let mut uncertain = Vec::new();
    for (path, row) in rows.iter_mut() {
        let Some(delta) = row.delta.as_mut().filter(|delta| delta.needs_content_id()) else {
            continue;
        };
        if row.target.kind == ChangeKind::Submodule {
            continue;
        }
        let could_be_unchanged =
            row.target.kind == ChangeKind::Edited && delta.old_mode == delta.new_mode;
        if let Some(indexed) = status.indexed.get(path) {
            if indexed.matches_worktree {
                delta.new_id.clone_from(&indexed.id);
            } else if could_be_unchanged
                && indexed.id != delta.old_id
                && row.target.allowed(root, policy)
            {
                // An unstaged edit can restore the contents from the base,
                // even though the index still differs from that base.
                uncertain.push(path.clone());
            }
        } else if !status.dirty.contains(path) {
            if !against_head && index_changes.is_none() {
                index_changes = Some(raw(git, root, base, Command::CachedRaw)?);
            }
            let index_delta = index_changes
                .as_ref()
                .and_then(|changes| changes.get(path))
                .and_then(|row| row.delta.as_ref());
            if let Some(index_delta) = index_delta {
                delta.new_id.clone_from(&index_delta.new_id);
            } else if could_be_unchanged {
                // Status found no edit against the index, and the index
                // agrees with the comparison base at this path.
                delta.new_id.clone_from(&delta.old_id);
            }
        } else if could_be_unchanged && row.target.allowed(root, policy) {
            // Unmerged entries have no single indexed object to compare.
            uncertain.push(path.clone());
        }
    }
    if !uncertain.is_empty() {
        let ids = working_ids(git, root, base, uncertain.iter().map(PathBuf::as_path))?;
        for path in uncertain {
            if let Some(delta) = rows.get_mut(&path).and_then(|row| row.delta.as_mut()) {
                delta
                    .new_id
                    .clone_from(ids.get(&path).unwrap_or(&delta.old_id));
            }
        }
    }
    rows.retain(|_, row| {
        row.target.kind != ChangeKind::Edited
            || row.delta.as_ref().is_none_or(|delta| {
                delta.old_mode != delta.new_mode || delta.old_id != delta.new_id
            })
    });
    Ok(())
}

/// The default branch, by the rule in order: the branch `land.default`
/// names, the branch `refs/remotes/origin/HEAD` points at, `main`, `master`;
/// each only when a local branch has that name.
pub(super) fn default_rule<'a, T>(
    configured: Option<&'a str>,
    origin: Option<&'a str>,
    locals: &'a HashMap<&'a str, T>,
) -> Option<(&'a str, &'a T)> {
    let configured = configured.map(|branch| branch.strip_prefix("refs/heads/").unwrap_or(branch));
    [configured, origin, Some("main"), Some("master")]
        .into_iter()
        .flatten()
        .find_map(|branch| locals.get_key_value(branch).map(|(name, tip)| (*name, tip)))
}

fn local_default(git: &Git<'_>, root: &Path) -> io::Result<Option<(String, String)>> {
    let refs = required(git, root, Command::Refs, &[], None)?;
    let locals: HashMap<_, _> = refs
        .split(|&byte| byte == b'\n')
        .filter_map(|line| {
            let mut fields = line.split(|&byte| byte == 0);
            let branch = std::str::from_utf8(fields.next()?.strip_prefix(b"refs/heads/")?).ok()?;
            let oid = oid(fields.next()?).ok()?;
            Some((branch, oid))
        })
        .collect();
    let configured = git.output(root, Command::Default, &[], None)?;
    let configured = configured
        .as_deref()
        .and_then(|bytes| std::str::from_utf8(trim(bytes)).ok());
    if let Some((branch, tip)) = default_rule(configured, None, &locals) {
        if configured.is_some_and(|configured| {
            configured.strip_prefix("refs/heads/").unwrap_or(configured) == branch
        }) {
            return Ok(Some((branch.to_owned(), (*tip).to_owned())));
        }
    }
    let origin = git.output(root, Command::OriginHead, &[], None)?;
    let origin = origin.as_deref().and_then(|bytes| {
        std::str::from_utf8(trim(bytes).strip_prefix(b"refs/remotes/origin/")?).ok()
    });
    Ok(default_rule(configured, origin, &locals)
        .map(|(branch, tip)| (branch.to_owned(), (*tip).to_owned())))
}

fn excludes(git: &Git<'_>, root: &Path) -> io::Result<Option<OsString>> {
    let output = git.output(root, Command::Excludes, &[], None)?;
    Ok(output.map(|mut bytes| {
        if bytes.last() == Some(&0) {
            bytes.pop();
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt as _;
            OsString::from_vec(bytes)
        }
        #[cfg(not(unix))]
        OsString::from(String::from_utf8_lossy(&bytes).into_owned())
    }))
}

pub(super) fn allowed(policy: &Policy, path: &Path, submodule: bool) -> bool {
    allowed_path(policy, path, submodule, false)
}

/// Judges a path a file had in a commit, as [`allowed`] judges one of the
/// working tree: a folder standing there today does not refuse it.
pub(super) fn allowed_in_commit(policy: &Policy, path: &Path) -> bool {
    allowed_path(policy, path, false, true)
}

fn allowed_path(policy: &Policy, path: &Path, submodule: bool, commit: bool) -> bool {
    if !policy.allows_spelling(path) || !policy.allows_canonical(path) {
        return false;
    }
    match path.symlink_metadata() {
        // The bytes for a commit file come from Git. A real directory
        // at the checked path is as safe to treat as absent as a missing file.
        Ok(metadata) if commit && metadata.is_dir() => {
            path.canonicalize().is_ok_and(|canonical| canonical == path)
        }
        Ok(metadata) if metadata.is_symlink() || (submodule && metadata.is_dir()) => {
            path.parent().is_some_and(|parent| {
                parent
                    .canonicalize()
                    .is_ok_and(|canonical| canonical == parent)
            })
        }
        Ok(_) => policy
            .check_absolute(path)
            .is_ok_and(|file| file.canonical == path),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            named_file::is_missing_without_links(path)
        }
        Err(_) => false,
    }
}

pub(super) fn nul_records(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|&byte| byte == 0)
        .take_while(|record| !record.is_empty())
}

fn number(bytes: &[u8]) -> io::Result<u64> {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| text.parse().ok())
        .ok_or_else(invalid)
}

pub(super) fn oid(bytes: &[u8]) -> io::Result<&str> {
    let bytes = trim(bytes);
    if !matches!(bytes.len(), 40 | 64) || !bytes.iter().all(u8::is_ascii_hexdigit) {
        return Err(invalid());
    }
    std::str::from_utf8(bytes).map_err(|_| invalid())
}

pub(super) fn trim(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(b"\n").unwrap_or(bytes)
}

pub(super) fn required(
    git: &Git<'_>,
    root: &Path,
    command: Command,
    args: &[&OsStr],
    excludes: Option<&OsStr>,
) -> io::Result<Vec<u8>> {
    git.output(root, command, args, excludes)?
        .ok_or_else(invalid)
}

pub(super) fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

pub(super) fn ms(duration: std::time::Duration) -> u64 {
    duration.as_millis().try_into().unwrap_or(u64::MAX)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_folder_at_a_commits_path_relaxes_only_the_regular_file_test() {
        let mut nonce = [0; 8];
        getrandom::fill(&mut nonce).unwrap();
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("commit-path-{:016x}", u64::from_ne_bytes(nonce)));
        for folder in ["tool", ".env", "private/tool", "open/tool"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        std::os::unix::fs::symlink("open", root.join("alias")).unwrap();
        let policy = Policy::for_server(&crate::config::NamedFilesConfig {
            extra_secrets: vec![format!("{}/private/**", root.display())],
            ..Default::default()
        });
        let judged = |path: &str| allowed_in_commit(&policy, &root.join(path));
        let verdicts = [
            "tool",
            ".env",
            "private/tool",
            // Its folder is a link.
            "alias/tool",
        ]
        .map(judged);
        let today = allowed(&policy, &root.join("tool"), false);
        std::os::unix::fs::symlink("open/tool", root.join("link")).unwrap();
        std::fs::write(root.join("file"), "").unwrap();
        let link = allowed_in_commit(&policy, &root.join("link"));
        let under_a_file = allowed_in_commit(&policy, &root.join("file/main.txt"));
        // A folder outside every allowed root.
        let outside = allowed_in_commit(&policy, Path::new("/usr/bin"));
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(verdicts, [true, false, false, false]);
        assert!(!today);
        assert!(!outside);
        // The bytes come from Git and today's link is never followed, so it
        // does not matter where it leads.
        assert!(link);
        assert!(!under_a_file);
    }
}
