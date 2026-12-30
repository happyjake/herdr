//! The commit names printed by one pane and their last completed reach check.
mod batch;
mod marks;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use crate::api::schema::{
    CheckoutEntry, LandedCommit, NamedCommitGroup, NamedCommitMark, PaneNamedCommits,
    PaneReadResult, PaneTarget, ResponseResult,
};
use crate::api::ApiRequestSender;

use super::super::{output, Listing, PaneFiles, ReadContext, SharedNamedFiles};
use super::checkout::{ms, Answer, Query, Work};
use super::commits::{Commit, CommitEntry, Given};
use super::git_lane::{Lane, Ready};
use super::repository::Repository;
use super::{
    checkouts, failure, lookup_pane, remaining, reply, Context, PrepareError, HOLD, RETRY_MS,
};

pub(super) use batch::header as batch_header;
pub(super) use batch::setting_at;
pub(super) use batch::{read as read_batch, Batch};

const NAMED_LIMIT: usize = 512;
const NEGATIVE_LIMIT: usize = 512;
const PENDING_LIMIT: usize = 512;
const GROUPS: usize = 12;
const COMMITS_PER_GROUP: usize = 30;
const WITNESSES: usize = 8;
const REACH_AGE: Duration = Duration::from_secs(5);
const CONFIRM_INTERVAL: Duration = Duration::from_secs(2);
const NEGATIVE_AGE: Duration = Duration::from_secs(30);
const JOB_LIMIT: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(in crate::api::named_files) struct NamedCommits(Mutex<State>, Condvar);

impl NamedCommits {
    pub(in crate::api::named_files) fn retire(&self) {
        let _state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        self.1.notify_all();
    }
}

fn interval(default: Duration, _test_variable: &str) -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var(_test_variable)
        .ok()
        .and_then(|ms| ms.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    default
}

impl fmt::Debug for NamedCommits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NamedCommits").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct State {
    words: HashMap<String, Word>,
    named: HashMap<String, Named>,
    sequence: u64,
    seen: output::Seen,
    reach: Option<Arc<Judgment>>,
    judging: bool,
    confirming: bool,
    started: Option<Instant>,
    confirmed: Option<Instant>,
    asked: Option<Instant>,
}

struct Word {
    printed: u64,
    verdict: Verdict,
}

enum Verdict {
    Queued,
    Confirming,
    Confirmed(String),
    Negative { checked: Instant, printed: u64 },
    Unfinished { after: Instant },
}

#[derive(Clone)]
struct Named {
    commit: Commit,
    repository: PathBuf,
    printed: u64,
}

struct Judgment {
    begun: Instant,
    finished: Instant,
    listing: Weak<Listing>,
    repositories: Vec<Reachable>,
}

struct Reachable {
    repo: Repository,
    group: Option<GroupCheckout>,
    witnesses: Vec<checkouts::NamedReach>,
}

struct GroupCheckout {
    repo: Repository,
    checkout: CheckoutEntry,
    work: bool,
}

impl Judgment {
    fn current(&self, listing: &Arc<Listing>) -> bool {
        self.listing.ptr_eq(&Arc::downgrade(listing))
    }

    fn entry(&self, repository: &Path) -> Option<&Reachable> {
        self.repositories
            .iter()
            .find(|entry| entry.repo.common_dir == repository)
    }

    fn gained_repositories(&self, before: Option<&Self>) -> bool {
        self.repositories
            .iter()
            .any(|entry| before.is_none_or(|before| before.entry(&entry.repo.common_dir).is_none()))
    }
}

impl State {
    fn publish_reach(&mut self, judgment: Arc<Judgment>) {
        if self
            .reach
            .as_ref()
            .is_some_and(|held| held.begun > judgment.begun)
        {
            return;
        }
        let gained = judgment.gained_repositories(self.reach.as_deref());
        self.reach = Some(judgment);
        if gained {
            for word in self.words.values_mut() {
                if matches!(word.verdict, Verdict::Negative { .. }) {
                    word.verdict = Verdict::Queued;
                }
            }
        }
    }

    fn prune(&mut self) {
        let mut expired = Vec::new();
        let mut negative = Vec::new();
        let mut unfinished = Vec::new();
        let mut queued = Vec::new();
        for (text, word) in &self.words {
            match &word.verdict {
                Verdict::Confirmed(id) if !self.named.contains_key(id) => {
                    expired.push(text.clone())
                }
                Verdict::Negative { .. } => negative.push((word.printed, text.clone())),
                Verdict::Unfinished { .. } => unfinished.push((word.printed, text.clone())),
                Verdict::Queued => queued.push((word.printed, text.clone())),
                _ => {}
            }
        }
        for (words, limit) in [
            (&mut negative, NEGATIVE_LIMIT),
            (&mut unfinished, PENDING_LIMIT),
            (&mut queued, PENDING_LIMIT),
        ] {
            if words.len() > limit {
                words.sort_unstable();
                expired.extend(words.drain(..words.len() - limit).map(|(_, text)| text));
            }
        }
        for word in expired {
            self.words.remove(&word);
        }
    }

    fn pending(&self) -> usize {
        self.words
            .values()
            .filter(|word| matches!(word.verdict, Verdict::Queued | Verdict::Confirming))
            .count()
    }

    fn asked_recently(&self) -> bool {
        self.asked.is_some_and(|asked| asked.elapsed() < REACH_AGE)
    }
}

pub(in crate::api::named_files) fn commit_marks(
    shared: &SharedNamedFiles,
    listing: &Arc<Listing>,
    api_tx: &ApiRequestSender,
    context: &ReadContext,
    read: &PaneReadResult,
    text: &str,
    window: Option<output::Window>,
) -> Vec<NamedCommitMark> {
    let Some(table) = context.table.upgrade().filter(|table| !table.is_retired()) else {
        return Vec::new();
    };
    let marks = marks::scan(
        text,
        read.format,
        read.cols,
        read.files.as_deref().unwrap_or_default(),
    );
    let (marks, judge) = {
        let mut state = table
            .named_commits
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let rows = window.map_or_else(Vec::new, |window| state.seen.observe(window));
        // The scan claims distinct candidates from the bottom. Assign naming
        // order from the top, so the last printed row is newest.
        for mark in marks.iter().rev() {
            let newly_printed = mark
                .parts
                .iter()
                .any(|part| rows.get(part.line) == Some(&true));
            if let Some(word) = state.words.get_mut(&mark.word) {
                if matches!(word.verdict, Verdict::Unfinished { after } if Instant::now() >= after)
                {
                    word.verdict = Verdict::Queued;
                }
            }
            if !newly_printed && state.words.contains_key(&mark.word) {
                continue;
            }
            state.sequence += 1;
            let printed = state.sequence;
            let word = state.words.entry(mark.word.clone()).or_insert(Word {
                printed,
                verdict: Verdict::Queued,
            });
            word.printed = printed;
            match &word.verdict {
                Verdict::Negative {
                    checked,
                    printed: previous,
                } if checked.elapsed() >= NEGATIVE_AGE && printed > *previous => {
                    word.verdict = Verdict::Queued;
                }
                Verdict::Confirmed(id) => {
                    let id = id.clone();
                    if let Some(named) = state.named.get_mut(&id) {
                        named.printed = printed;
                    }
                }
                _ => {}
            }
        }
        state.asked = Some(Instant::now());
        let judgment = state
            .reach
            .as_ref()
            .filter(|judgment| judgment.current(listing));
        let judge = !marks.is_empty() || !state.named.is_empty();
        let marks = marks
            .into_iter()
            .filter_map(|mark| {
                let entry = state.words.get(&mark.word)?;
                let Verdict::Confirmed(id) = &entry.verdict else {
                    return None;
                };
                let named = state.named.get(id)?;
                judgment?.entry(&named.repository)?;
                Some(NamedCommitMark {
                    id: id.clone(),
                    parts: mark.parts,
                })
            })
            .take(marks::MARKS)
            .collect();
        state.prune();
        (marks, judge)
    };
    launch(shared, listing, api_tx, read.pane_id.clone(), &table, judge);
    marks
}

fn launch(
    shared: &SharedNamedFiles,
    listing: &Arc<Listing>,
    api_tx: &ApiRequestSender,
    pane: String,
    table: &Arc<PaneFiles>,
    judge: bool,
) {
    let lane = shared.changes.clone();
    let api_tx = api_tx.clone();
    let access = shared.access.clone();
    let owner = Arc::downgrade(table);
    let mut state = table
        .named_commits
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let judgment_due = judge
        && !state.judging
        && state
            .reach
            .as_ref()
            .filter(|held| held.current(listing))
            .is_none_or(|held| held.finished.elapsed() >= REACH_AGE);
    if judgment_due {
        let job = Job {
            lane: lane.clone(),
            listing: shared.current(),
            api_tx: api_tx.clone(),
            pane: pane.clone(),
            owner: owner.clone(),
            access: access.clone(),
        };
        if crate::thread_spawn::spawn_named("herdr-commit-reach", move || job.refresh()).is_ok() {
            state.judging = true;
        }
    }
    if !state.confirming
        && state
            .words
            .values()
            .any(|word| matches!(word.verdict, Verdict::Queued))
    {
        let job = Job {
            lane,
            listing: shared.current(),
            api_tx,
            pane,
            owner,
            access,
        };
        let shared = shared.clone();
        if crate::thread_spawn::spawn_named("herdr-confirm-commits", move || job.confirm(&shared))
            .is_ok()
        {
            state.confirming = true;
        }
    }
}

struct Job {
    lane: Lane,
    listing: Arc<Listing>,
    api_tx: ApiRequestSender,
    pane: String,
    owner: Weak<PaneFiles>,
    access: Arc<super::super::open::OpenState>,
}

impl Job {
    fn refresh(&self) {
        let Some(table) = self.owner.upgrade() else {
            return;
        };
        let read = self.judge(&table);
        let mut state = table
            .named_commits
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.judging = false;
        if let Some(judgment) = read {
            state.publish_reach(judgment);
        }
    }

    fn judge(&self, table: &PaneFiles) -> Option<Arc<Judgment>> {
        let begun = Instant::now();
        let context = lookup_pane(String::new(), self.pane.clone(), &self.api_tx).ok()?;
        let listing = context.listing(&self.listing);
        if context.reach.changing() {
            return None;
        }
        let checks = super::repository::Checks::until(begun + JOB_LIMIT);
        if !context.table.ptr_eq(&self.owner) || table.is_retired() {
            return None;
        }
        let policy = listing.policy.get()?;
        let policy = &policy.policy;
        let cwd = context.working_folder();
        let family = checkouts::resolve_family(&context, policy);
        let written = context.written.view_for_policy(policy);
        let independent = checkouts::family_reach(cwd.as_deref(), &family, policy);
        let reach = checkouts::reach(cwd.as_deref(), &family, table, policy, &written);
        // Confirmation can use the pane's own checked Git layout even
        // when the checkout cannot be given as a root or group.
        let own = cwd
            .as_deref()
            .and_then(|cwd| Repository::discover(cwd, policy).ok());
        let (work, _) = super::work::marks(&context, &listing, &self.lane);
        let other_repositories = reach.repositories.into_iter().filter(|repo| {
            own.as_ref()
                .is_none_or(|own| own.common_dir != repo.common_dir)
        });
        let repositories: Vec<_> = own
            .iter()
            .cloned()
            .chain(other_repositories)
            .take(checkouts::REPOSITORY_LIMIT)
            .filter_map(|repo| {
                let is_own = own.as_ref() == Some(&repo);
                let group = group_checkout(&repo, policy, is_own, &work);
                // The pane can confirm from its own Git layout even when
                // the place rules would withhold its checkout's label.
                if !is_own && group.is_none() {
                    return None;
                }
                let independent = is_own
                    || independent
                        .repositories
                        .iter()
                        .any(|seen| seen.common_dir == repo.common_dir);
                // Written reach may disappear before the next judgment.
                // Keep Named file and opened-folder alternatives together.
                let witnesses = reach
                    .named
                    .iter()
                    .filter(|named| !independent && named.repo.common_dir == repo.common_dir)
                    .take(WITNESSES)
                    .cloned()
                    .collect();
                Some(Reachable {
                    repo,
                    group,
                    witnesses,
                })
            })
            .collect();
        if checks.incomplete() {
            return None;
        }
        Some(Arc::new(Judgment {
            begun,
            finished: Instant::now(),
            listing: Arc::downgrade(&listing),
            repositories,
        }))
    }

    fn confirm(mut self, shared: &SharedNamedFiles) {
        let Some(table) = self.owner.upgrade() else {
            return;
        };
        let (state, wake) = (&table.named_commits.0, &table.named_commits.1);
        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if table.is_retired()
                || !state.asked_recently()
                || !state
                    .words
                    .values()
                    .any(|word| matches!(word.verdict, Verdict::Queued))
            {
                state.confirming = false;
                return;
            }
            let now = Instant::now();
            let due = state.started.map(|at| at + CONFIRM_INTERVAL);
            // The pane's timer takes a slot only when its job can run.
            if due.is_none_or(|due| now >= due) {
                if let Some(slot) = self.lane.confirmation_slot() {
                    self.listing = shared.current();
                    state.started = Some(now);
                    drop(state);
                    self.confirm_once(&table, now);
                    drop(slot);
                    state = table
                        .named_commits
                        .0
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    continue;
                }
            }
            let delay = due.map_or(Duration::ZERO, |due| due.saturating_duration_since(now));
            let delay = if delay.is_zero() {
                Duration::from_millis(100)
            } else {
                delay
            };
            let lease = state.asked.map_or(Duration::ZERO, |asked| {
                (asked + REACH_AGE).saturating_duration_since(now)
            });
            state = wake
                .wait_timeout(state, delay.min(lease))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn confirm_once(&self, table: &PaneFiles, started: Instant) {
        let until = started + interval(JOB_LIMIT, "HERDR_TEST_COMMIT_JOB_MS");
        let judgment = self.judge(table);
        let mut words: Vec<_> = {
            let mut state = table
                .named_commits
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(reach) = &judgment {
                state.publish_reach(reach.clone());
            }
            state
                .words
                .iter_mut()
                .filter_map(|(key, word)| {
                    if matches!(word.verdict, Verdict::Queued) {
                        word.verdict = Verdict::Confirming;
                        Some(key.clone())
                    } else {
                        None
                    }
                })
                .collect()
        };
        words.sort_unstable();
        let mut all_answered = judgment.is_some();
        let mut blocked = HashSet::new();
        if let Some(judgment) = &judgment {
            for (index, reachable) in judgment.repositories.iter().enumerate() {
                if words.is_empty() {
                    break;
                }
                let deadline = Instant::now()
                    + remaining(until) / (judgment.repositories.len() - index) as u32;
                let work = Work {
                    repo: reachable.repo.clone(),
                    query: Query::NamedBatch {
                        words: words.clone(),
                        deadline,
                    },
                    listing: judgment
                        .listing
                        .upgrade()
                        .unwrap_or_else(|| self.listing.clone()),
                    checkout_id: super::checkout_id(&reachable.repo.root),
                    owner: self.owner.clone(),
                    access: self.access.clone(),
                };
                let ready = self.ask(table, work, deadline);
                let Some(Answer::NamedBatch(batch)) =
                    ready.as_ref().map(|ready| ready.answer.as_ref())
                else {
                    all_answered = false;
                    continue;
                };
                let mut state = table
                    .named_commits
                    .0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let mut commits = table.commits.lock().unwrap_or_else(PoisonError::into_inner);
                words.retain(|text| {
                    if blocked.contains(text) {
                        return true;
                    }
                    let Some(answer) = batch.answers.get(text) else {
                        return true;
                    };
                    let Some(word) = state.words.get_mut(text) else {
                        return false;
                    };
                    let printed = word.printed;
                    if let Some(commit) = answer {
                        let given = &commits.give(
                            &reachable.repo,
                            &[Given {
                                commit,
                                path_then: None,
                            }],
                            false,
                        );
                        if let Some(id) = given.first() {
                            word.verdict = Verdict::Confirmed(id.clone());
                            commits.remember_named(id);
                            state
                                .named
                                .entry(id.clone())
                                .and_modify(|held| {
                                    held.printed = held.printed.max(printed);
                                })
                                .or_insert_with(|| Named {
                                    commit: commit.clone(),
                                    repository: reachable.repo.common_dir.clone(),
                                    printed,
                                });
                            state.confirmed = Some(Instant::now());
                        }
                    } else {
                        blocked.insert(text.clone());
                        return true;
                    }
                    false
                });
                let excess = state.named.len().saturating_sub(NAMED_LIMIT);
                if excess != 0 {
                    let mut order: Vec<_> = state
                        .named
                        .iter()
                        .map(|(id, entry)| (entry.printed, id.clone()))
                        .collect();
                    order.sort_unstable();
                    for (_, id) in order.into_iter().take(excess) {
                        state.named.remove(&id);
                        commits.unpin_named(&id);
                    }
                }
            }
        }
        let mut state = table
            .named_commits
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let after = started + interval(NEGATIVE_AGE, "HERDR_TEST_COMMIT_RETRY_MS");
        // Reach can expand while Git is answering an earlier judgment.
        let gained = state
            .reach
            .as_ref()
            .is_some_and(|reach| reach.gained_repositories(judgment.as_deref()));
        for text in words {
            if let Some(word) = state.words.get_mut(&text) {
                word.verdict = if !all_answered {
                    Verdict::Unfinished { after }
                } else if gained {
                    Verdict::Queued
                } else {
                    Verdict::Negative {
                        checked: Instant::now(),
                        printed: word.printed,
                    }
                };
            }
        }
        state.prune();
    }

    fn ask(&self, table: &PaneFiles, work: Work, deadline: Instant) -> Option<Ready> {
        let wanted = || {
            !table.is_retired()
                && Instant::now() < deadline
                && table
                    .named_commits
                    .0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .asked_recently()
        };
        if !wanted() {
            return None;
        }
        let flight = self.lane.queue_work(work.clone())?;
        while wanted() {
            if let Some(ready) = flight.wait(remaining(deadline).min(Duration::from_millis(100))) {
                return Some(ready);
            }
            flight.renew(&work);
        }
        flight.withdraw(&self.owner);
        None
    }
}

/// The judged place of the main checkout of `repo`'s repository: its root,
/// or a bare repository's administrative directory.
pub(super) fn main_root(repo: &Repository, policy: &super::policy::Policy) -> Option<PathBuf> {
    if bare(repo).ok()? {
        return policy.judge_git_place(&repo.common_dir).ok();
    }
    let root = if repo.git_dir == repo.common_dir {
        // The Git directory of a main checkout can lie apart from it, as a
        // submodule's does.
        repo.root.as_path()
    } else {
        repo.common_dir
            .ends_with(".git")
            .then(|| repo.common_dir.parent())
            .flatten()?
    };
    if repo.git_dir != repo.common_dir {
        // A linked checkout can name a main folder used only for storage.
        checkouts::main_checkout(repo, policy).ok()?;
        return Some(root.to_owned());
    }
    let main = checkouts::may_give(root, policy).ok()?;
    (main.common_dir == repo.common_dir).then_some(main.root)
}

pub(super) fn bare(repo: &Repository) -> io::Result<bool> {
    match &repo.external {
        Some(config) => Ok(config.bare),
        None => bare_storage(&repo.common_dir),
    }
}

pub(super) fn bare_storage(dir: &Path) -> io::Result<bool> {
    Ok(is_bare(setting_at(&dir.join("config"), "core", "bare")?))
}

fn is_bare(value: Option<String>) -> bool {
    value.is_some_and(|value| {
        ["true", "yes", "on", "1"]
            .iter()
            .any(|bare| value.eq_ignore_ascii_case(bare))
    })
}

pub(super) fn reached(
    table: &PaneFiles,
    context: &Context,
    root: &Path,
    policy: &super::policy::Policy,
) -> Option<Repository> {
    let cwd = context.working_folder();
    if let Some(own) = cwd
        .as_deref()
        .and_then(|folder| Repository::discover(folder, policy).ok())
        .filter(|own| own.root == root)
    {
        return Some(own);
    }
    reached_given(table, context, cwd.as_deref(), root, policy)
}

fn reached_given(
    table: &PaneFiles,
    context: &Context,
    cwd: Option<&Path>,
    root: &Path,
    policy: &super::policy::Policy,
) -> Option<Repository> {
    let repo = checkouts::reached_given(table, context, cwd, root, policy)?;
    main_root(&repo, policy)?;
    Some(repo)
}

pub(super) fn reached_commit(
    table: &PaneFiles,
    context: &Context,
    commit: &CommitEntry,
    policy: &super::policy::Policy,
) -> Option<Repository> {
    let cwd = context.working_folder();
    let common = &commit.checked_repo.common_dir;
    // The same id can be listed from another worktree of the repository.
    // A file id still names a path in the checkout that issued it.
    if let Some(own) = cwd
        .as_deref()
        .and_then(|folder| Repository::discover(folder, policy).ok())
        .filter(|own| {
            (own.root == commit.root && &own.common_dir == common)
                || own.shares_checked_objects(&commit.checked_repo)
        })
    {
        return Some(own);
    }
    reached_given(table, context, cwd.as_deref(), &commit.root, policy)
        .filter(|repo| &repo.common_dir == common)
        .or_else(|| {
            let family = checkouts::resolve_family(context, policy);
            let written = context.written.view_for_policy(policy);
            let reach = checkouts::reach(cwd.as_deref(), &family, table, policy, &written);
            let repo = reach
                .repositories
                .into_iter()
                .find(|repo| &repo.common_dir == common)?;
            let given = checkouts::may_give(&repo.root, policy).ok()?;
            main_root(&given, policy)?;
            (&given.common_dir == common).then_some(given)
        })
}

fn held_checkout(
    lane: &Lane,
    reachable: &Reachable,
    group: &GroupCheckout,
    judgment: &Judgment,
) -> Option<CheckoutEntry> {
    let kept = lane.kept_worktrees(&reachable.repo)?;
    let Answer::Worktrees(worktrees) = kept.answer.as_ref() else {
        return None;
    };
    let checkout = worktrees.held_entry(&group.repo)?;
    (kept.finished >= judgment.begun
        || (checkout.branch == group.checkout.branch
            && checkout.default_branch == group.checkout.default_branch))
        .then_some(checkout)
}

fn group_checkout(
    repo: &Repository,
    policy: &super::policy::Policy,
    own: bool,
    work: &HashSet<PathBuf>,
) -> Option<GroupCheckout> {
    if checkouts::may_give(&repo.root, policy).ok().as_ref() != Some(repo) {
        return None;
    }
    let main = main_root(repo, policy)?;
    let display = if own {
        repo.clone()
    } else {
        checkouts::may_give(&main, policy)
            .ok()
            .filter(|main| main.common_dir == repo.common_dir)
            .unwrap_or_else(|| repo.clone())
    };
    Some(GroupCheckout {
        checkout: checkout_from_disk(&display, &main),
        work: work.contains(&display.root),
        repo: display,
    })
}

fn checkout_from_disk(repo: &Repository, main: &Path) -> CheckoutEntry {
    use super::search::history::{read_ref, Head};
    let branch = read_ref(&repo.git_dir.join("HEAD"))
        .ok()
        .flatten()
        .and_then(|head| head.strip_prefix("ref: refs/heads/").map(str::to_owned));
    let configured = batch::local_setting(repo, "land", "default")
        .ok()
        .flatten()
        .map(|name| name.strip_prefix("refs/heads/").unwrap_or(&name).to_owned());
    let origin = checkouts::origin_head(repo).flatten();
    let default_branch = [
        configured.as_deref(),
        origin.as_deref(),
        Some("main"),
        Some("master"),
    ]
    .into_iter()
    .flatten()
    .find(|name| matches!(Head::branch(repo, name), Ok(Head::Object(_))))
    .map(str::to_owned);
    let on_default = branch.is_some() && branch == default_branch;
    CheckoutEntry {
        id: super::checkout_id(&repo.root),
        repo: checkouts::folder_name(main),
        name: checkouts::folder_name(&repo.root),
        branch,
        default_branch,
        on_default,
        own: false,
        main: repo.root == main,
        work: false,
        ahead: on_default.then_some(0),
        total: None,
        hidden: None,
    }
}

pub(in crate::api) fn handle_named_commits(
    id: String,
    params: PaneTarget,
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
        let api_tx = api_tx.clone();
        let pane = params.pane_id.clone();
        let shared = shared.clone();
        move |context: super::Context, listing: Arc<Listing>| {
            let table = context
                .table
                .upgrade()
                .filter(|table| !table.is_retired())
                .ok_or(PrepareError::Error("pane_not_found"))?;
            let refresh = {
                let mut state = table
                    .named_commits
                    .0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                state.asked = Some(Instant::now());
                !state.named.is_empty() || !state.words.is_empty()
            };
            launch(&shared, &listing, &api_tx, pane, &table, refresh);
            let (held, entries, pending, confirmed) = {
                let state = table
                    .named_commits
                    .0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                (
                    state.reach.clone(),
                    state.named.clone(),
                    state.pending() + usize::from(context.reach.changing()),
                    state.confirmed,
                )
            };
            let mut groups = Vec::new();
            let mut granted = Vec::new();
            if let (Some(held), Some(policy)) = (
                held.filter(|held| held.current(&listing)),
                listing.policy.get(),
            ) {
                let policy = &policy.policy;
                let mut candidates: HashMap<_, Vec<_>> = HashMap::new();
                for (id, named) in entries {
                    candidates
                        .entry(named.repository.clone())
                        .or_default()
                        .push((id, named));
                }
                let family = checkouts::resolve_family(&context, policy);
                let cwd = context.working_folder();
                let written = context.written.view_for_policy(policy);
                let independent = checkouts::independent_reach(
                    cwd.as_deref(),
                    &family,
                    policy,
                    written.repos().into_iter().map(|candidate| candidate.repo),
                );
                let own = independent.own.as_ref().map(|repo| &repo.root);
                let independent: HashSet<_> = independent
                    .repositories
                    .iter()
                    .map(|repo| &repo.common_dir)
                    .collect();
                let mut walk = checkouts::Walk::new(policy);
                for (repository, mut entries) in candidates {
                    let Some(reachable) = held.entry(&repository) else {
                        continue;
                    };
                    let Some(group) = &reachable.group else {
                        continue;
                    };
                    let root = group.repo.root.clone();
                    let Ok(given) = checkouts::may_give(&root, policy) else {
                        continue;
                    };
                    if given != group.repo || main_root(&given, policy).is_none() {
                        continue;
                    }
                    let Some(grant) = checkouts::Grant::check(&given, policy) else {
                        continue;
                    };
                    if !independent.contains(&reachable.repo.common_dir)
                        && !reachable.witnesses.iter().any(|witness| {
                            witness
                                .recheck(&mut walk, &table)
                                .is_some_and(|repo| repo.common_dir == reachable.repo.common_dir)
                        })
                    {
                        continue;
                    }
                    entries.sort_unstable_by_key(|(_, named)| std::cmp::Reverse(named.printed));
                    let first = &entries[0].1;
                    let mut checkout = held_checkout(&shared.changes, reachable, group, &held)
                        .unwrap_or_else(|| group.checkout.clone());
                    checkout.own = own == Some(&root);
                    if let Some(count) = shared.changes.kept_count(&given, &listing) {
                        match count.answer.as_ref() {
                            Answer::Listed(report) => {
                                checkout.total = Some(report.total);
                                checkout.hidden = Some(report.hidden);
                                checkout.work = group.work;
                            }
                            Answer::GitFailed(_) | Answer::RepositoryRefused => {
                                checkout.work = group.work && count.work_header.is_some();
                            }
                            _ => {}
                        }
                    }
                    let newest = first.printed;
                    let more = entries.len() > COMMITS_PER_GROUP;
                    let commits = entries
                        .into_iter()
                        .take(COMMITS_PER_GROUP)
                        .map(|(id, named)| LandedCommit {
                            id,
                            short: named.commit.short,
                            subject: named.commit.subject,
                            at: named.commit.at,
                        })
                        .collect();
                    groups.push((
                        newest,
                        grant,
                        NamedCommitGroup {
                            checkout,
                            commits,
                            more,
                        },
                    ));
                }
                groups.sort_unstable_by_key(|(newest, _, group)| {
                    (!group.checkout.own, std::cmp::Reverse(*newest))
                });
                granted.extend(
                    groups
                        .iter()
                        .take(GROUPS)
                        .map(|(_, grant, _)| grant.clone()),
                );
            }
            Ok((
                table,
                PaneNamedCommits {
                    groups: groups
                        .into_iter()
                        .take(GROUPS)
                        .map(|(_, _, group)| group)
                        .collect(),
                    pending,
                    retry_ms: (pending > 0).then_some(RETRY_MS),
                    age_ms: confirmed.map_or(0, |at| ms(at.elapsed())),
                },
                granted,
            ))
        }
    };
    let Some(resolved) = resolve.resolve(resolver) else {
        return failure(id, "changes_busy");
    };
    let (table, groups, granted) = match resolved.recv_timeout(remaining(deadline)) {
        Ok(Ok(answer)) => answer,
        Ok(Err(PrepareError::Pending)) => {
            return reply(
                id,
                ResponseResult::PaneNamedCommits(PaneNamedCommits {
                    groups: Vec::new(),
                    pending: 1,
                    retry_ms: Some(RETRY_MS),
                    age_ms: 0,
                }),
            );
        }
        Ok(Err(PrepareError::Api(response))) => return response,
        Ok(Err(PrepareError::Error(code))) => return failure(id, code),
        _ => return failure(id, "changes_busy"),
    };
    if !Arc::ptr_eq(&listing, &shared.current()) {
        return failure(id, "changes_busy");
    }
    table
        .checkouts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .grant(&granted);
    reply(id, ResponseResult::PaneNamedCommits(groups))
}
