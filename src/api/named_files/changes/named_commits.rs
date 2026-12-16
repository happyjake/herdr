//! The commit names printed by one pane and their last completed reach check.
mod batch;
mod marks;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use crate::api::schema::{
    CheckoutEntry, LandedCommit, NamedCommitGroup, NamedCommitMark, PaneNamedCommits,
    PaneReadResult, PaneTarget, ReadSource, ResponseResult,
};
use crate::api::ApiRequestSender;

use super::super::{output, IdEntry, Listing, PaneFiles, ReadContext, SharedNamedFiles};
use super::checkout::{ms, Answer, Query, Work};
use super::commits::{Commit, Given};
use super::git_lane::Lane;
use super::repository::Repository;
use super::{
    checkouts, failure, lookup_pane, remaining, reply, Context, PrepareError, HOLD, RETRY_MS,
};

pub(super) use batch::header as batch_header;
pub(super) use batch::{read as read_batch, Batch};

const NAMED_LIMIT: usize = 512;
const NEGATIVE_LIMIT: usize = 512;
const PENDING_LIMIT: usize = 512;
const REPOSITORIES: usize = 8;
const GROUPS: usize = 12;
const COMMITS_PER_GROUP: usize = 30;
const WITNESSES: usize = 8;
const REACH_AGE: Duration = Duration::from_secs(5);
const CONFIRM_INTERVAL: Duration = Duration::from_secs(2);
const NEGATIVE_AGE: Duration = Duration::from_secs(30);
const JOB_LIMIT: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(in crate::api::named_files) struct NamedCommits(Mutex<State>);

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
    Unavailable { printed: u64 },
}

#[derive(Clone)]
struct Named {
    commit: Commit,
    checkout: CheckoutEntry,
    root: PathBuf,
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
    main: PathBuf,
    independent: bool,
    witnesses: Vec<IdEntry>,
}

impl Judgment {
    fn current(&self, listing: &Arc<Listing>) -> bool {
        self.listing.ptr_eq(&Arc::downgrade(listing))
    }

    fn entry(&self, root: &Path) -> Option<&Reachable> {
        self.repositories
            .iter()
            .find(|entry| entry.repo.root == root)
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
        let gained = judgment.repositories.iter().any(|entry| {
            self.reach.as_ref().is_none_or(|held| {
                !held
                    .repositories
                    .iter()
                    .any(|before| before.repo.common_dir == entry.repo.common_dir)
            })
        });
        self.reach = Some(judgment);
        if gained {
            for word in self.words.values_mut() {
                if matches!(
                    word.verdict,
                    Verdict::Negative { .. } | Verdict::Unavailable { .. }
                ) {
                    word.verdict = Verdict::Queued;
                }
            }
        }
    }

    fn prune(&mut self) {
        let mut expired = Vec::new();
        let mut negative = Vec::new();
        let mut queued = Vec::new();
        for (text, word) in &self.words {
            match &word.verdict {
                Verdict::Confirmed(id) if !self.named.contains_key(id) => {
                    expired.push(text.clone())
                }
                Verdict::Negative { .. } | Verdict::Unavailable { .. } => {
                    negative.push((word.printed, text.clone()))
                }
                Verdict::Queued => queued.push((word.printed, text.clone())),
                _ => {}
            }
        }
        for (words, limit) in [
            (&mut negative, NEGATIVE_LIMIT),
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
    source: Option<ReadSource>,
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
    let window =
        source.map(|source| output::Window::new(source, read.format, context.revision, text));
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
                Verdict::Unavailable { printed: previous } if printed > *previous => {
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
        let judge = !state.judging
            && (!marks.is_empty() || !state.named.is_empty())
            && judgment.is_none_or(|held| held.finished.elapsed() >= REACH_AGE);
        let marks = marks
            .into_iter()
            .filter_map(|mark| {
                let entry = state.words.get(&mark.word)?;
                let Verdict::Confirmed(id) = &entry.verdict else {
                    return None;
                };
                let named = state.named.get(id)?;
                judgment?.entry(&named.root)?;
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
    let listing = listing.clone();
    let access = shared.access.clone();
    let owner = Arc::downgrade(table);
    let mut state = table
        .named_commits
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if !state.confirming
        && state
            .started
            .is_none_or(|start| start.elapsed() >= CONFIRM_INTERVAL)
        && state
            .words
            .values()
            .any(|word| matches!(word.verdict, Verdict::Queued))
    {
        let job = Job {
            lane: lane.clone(),
            listing,
            api_tx,
            pane,
            owner,
            access,
        };
        if lane.coordinate_confirmation(move || job.confirm()) {
            state.confirming = true;
            state.started = Some(Instant::now());
        }
    } else if judge && !state.judging {
        let job = Job {
            lane: lane.clone(),
            listing,
            api_tx,
            pane,
            owner,
            access,
        };
        if lane.resolve(move || job.refresh()).is_some() {
            state.judging = true;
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
        if !context.table.ptr_eq(&self.owner) || table.is_retired() {
            return None;
        }
        let policy = self.listing.policy.get()?;
        let policy = &policy.policy;
        let cwd = context.working_folder();
        let family = checkouts::resolve_family(&context, policy);
        let independent = checkouts::family_reach(cwd.as_deref(), &family, policy);
        let reach = checkouts::reach(cwd.as_deref(), &family, table, policy);
        let mut repositories: Vec<_> = reach
            .repositories
            .into_iter()
            .take(REPOSITORIES)
            .filter_map(|repo| {
                let repo = checkouts::may_give(&repo.root, policy).ok()?;
                let main = main_root(&repo, policy)?;
                let independent = independent
                    .repositories
                    .iter()
                    .any(|seen| seen.common_dir == repo.common_dir);
                Some(Reachable {
                    repo,
                    main,
                    independent,
                    witnesses: Vec::new(),
                })
            })
            .collect();
        if repositories.iter().any(|repo| !repo.independent) {
            let mut walk = checkouts::Walk::new(policy);
            for entry in table.named_entries() {
                if repositories
                    .iter()
                    .all(|repo| repo.independent || repo.witnesses.len() == WITNESSES)
                {
                    break;
                }
                let Some(repo) = entry
                    .file
                    .canonical
                    .parent()
                    .and_then(|folder| walk.root_of(folder))
                    .and_then(|root| walk.repository(&root))
                else {
                    continue;
                };
                if let Some(reachable) = repositories.iter_mut().find(|reached| {
                    !reached.independent
                        && reached.repo.common_dir == repo.common_dir
                        && reached.witnesses.len() < WITNESSES
                }) {
                    if entry.judged(policy).is_some_and(|file| file.is_some()) {
                        reachable.witnesses.push(entry);
                    }
                }
            }
        }
        Some(Arc::new(Judgment {
            begun,
            finished: Instant::now(),
            listing: Arc::downgrade(&self.listing),
            repositories,
        }))
    }

    fn confirm(&self) {
        let Some(table) = self.owner.upgrade() else {
            return;
        };
        loop {
            self.confirm_once(&table);
            loop {
                let mut state = table
                    .named_commits
                    .0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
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
                let delay = state.started.map_or(Duration::ZERO, |start| {
                    CONFIRM_INTERVAL.saturating_sub(start.elapsed())
                });
                if delay.is_zero() {
                    state.started = Some(Instant::now());
                    break;
                }
                drop(state);
                std::thread::sleep(delay.min(Duration::from_millis(100)));
            }
        }
    }

    fn confirm_once(&self, table: &PaneFiles) {
        let until = Instant::now() + JOB_LIMIT;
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
        let mut definitive = judgment.is_some();
        if let Some(judgment) = judgment {
            for reachable in &judgment.repositories {
                if words.is_empty() {
                    break;
                }
                let work = Work {
                    repo: reachable.repo.clone(),
                    query: Query::NamedBatch {
                        main: reachable.main.clone(),
                        words: words.clone(),
                    },
                    listing: self.listing.clone(),
                    checkout_id: super::checkout_id(&reachable.repo.root),
                    owner: self.owner.clone(),
                    access: self.access.clone(),
                };
                let Some(flight) = self.lane.queue_work(work.clone()) else {
                    definitive = false;
                    break;
                };
                let ready = loop {
                    if let Some(ready) =
                        flight.wait(remaining(until).min(Duration::from_millis(200)))
                    {
                        break Some(ready);
                    }
                    let live = !table.is_retired()
                        && table
                            .named_commits
                            .0
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .asked_recently();
                    if !live || Instant::now() >= until {
                        flight.withdraw(&self.owner);
                        break None;
                    }
                    flight.renew(&work);
                };
                let Some(Answer::NamedBatch(batch)) =
                    ready.as_ref().map(|ready| ready.answer.as_ref())
                else {
                    definitive = false;
                    break;
                };
                let mut state = table
                    .named_commits
                    .0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let mut commits = table.commits.lock().unwrap_or_else(PoisonError::into_inner);
                words.retain(|text| {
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
                                    checkout: batch.checkout.clone(),
                                    root: reachable.repo.root.clone(),
                                    printed,
                                });
                            state.confirmed = Some(Instant::now());
                        }
                    } else {
                        word.verdict = Verdict::Negative {
                            checked: Instant::now(),
                            printed,
                        };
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
        for text in words {
            if let Some(word) = state.words.get_mut(&text) {
                word.verdict = if definitive {
                    Verdict::Negative {
                        checked: Instant::now(),
                        printed: word.printed,
                    }
                } else {
                    Verdict::Unavailable {
                        printed: word.printed,
                    }
                };
            }
        }
        state.prune();
    }
}

fn main_root(repo: &Repository, policy: &super::policy::Policy) -> Option<PathBuf> {
    if batch::local_setting(repo, "core", "bare")
        .ok()?
        .is_some_and(|value| {
            ["true", "yes", "on", "1"]
                .iter()
                .any(|bare| value.eq_ignore_ascii_case(bare))
        })
    {
        return policy.judge_place(&repo.common_dir).ok();
    }
    let root = repo
        .common_dir
        .ends_with(".git")
        .then(|| repo.common_dir.parent())
        .flatten()?;
    let main = checkouts::may_give(root, policy).ok()?;
    (main.common_dir == repo.common_dir).then_some(main.root)
}

pub(super) fn reached(
    table: &PaneFiles,
    context: &Context,
    root: &Path,
    policy: &super::policy::Policy,
) -> Option<Repository> {
    let cwd = context.working_folder();
    let repo = checkouts::reached_given(table, context, cwd.as_deref(), root, policy)?;
    main_root(&repo, policy)?;
    Some(repo)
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
    let resolver = {
        let api_tx = api_tx.clone();
        let id = id.clone();
        let pane = params.pane_id.clone();
        let listing = listing.clone();
        move || {
            let context = lookup_pane(id, pane, &api_tx)?;
            let table = context
                .table
                .upgrade()
                .filter(|table| !table.is_retired())
                .ok_or(PrepareError::Error("pane_not_found"))?;
            let (held, entries, pending, confirmed) = {
                let mut state = table
                    .named_commits
                    .0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                state.asked = Some(Instant::now());
                (
                    state.reach.clone(),
                    state.named.clone(),
                    state.pending(),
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
                        .entry(named.root.clone())
                        .or_default()
                        .push((id, named));
                }
                let family = checkouts::resolve_family(&context, policy);
                let cwd = context.working_folder();
                let independent = checkouts::family_reach(cwd.as_deref(), &family, policy);
                let own = independent.own.as_ref().map(|repo| &repo.root);
                let independent: HashSet<_> = independent
                    .repositories
                    .iter()
                    .map(|repo| &repo.common_dir)
                    .collect();
                for (root, mut entries) in candidates {
                    let Some(reachable) = held.entry(&root) else {
                        continue;
                    };
                    let Ok(given) = checkouts::may_give(&root, policy) else {
                        continue;
                    };
                    if given != reachable.repo || main_root(&given, policy).is_none() {
                        continue;
                    }
                    if !independent.contains(&reachable.repo.common_dir)
                        && !reachable.witnesses.iter().any(|witness| {
                            table
                                .named_entry(&witness.file.canonical, witness.seq)
                                .and_then(|entry| entry.judged(policy))
                                .flatten()
                                .and_then(|file| {
                                    Repository::discover(file.canonical.parent()?, policy).ok()
                                })
                                .is_some_and(|repo| repo.common_dir == reachable.repo.common_dir)
                        })
                    {
                        continue;
                    }
                    entries.sort_unstable_by_key(|(_, named)| std::cmp::Reverse(named.printed));
                    let first = &entries[0].1;
                    let mut checkout = first.checkout.clone();
                    checkout.own = own == Some(&root);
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
                        root,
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
                        .map(|(_, root, group)| (group.checkout.id.clone(), root.clone())),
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
    let Some(resolved) = shared.changes.resolve(resolver) else {
        return failure(id, "changes_busy");
    };
    let (table, groups, granted) = match resolved.recv_timeout(remaining(deadline)) {
        Ok(Ok(answer)) => answer,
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
