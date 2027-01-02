//! Checkout admission, Git invocation and child lifetime.
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Condvar, Mutex, OnceLock, PoisonError, Weak,
};
use std::time::{Duration, Instant};

use super::super::{policy::Policy, Listing, PaneFiles};
use super::checkout::{Answer, CheckoutFactsStamp, Query, Work};
use super::commits::Cards;
use super::repository::Repository;
use super::search::index;
use super::search::Searches;
use crate::api::schema::{ChangeCheckout, WorkCheckout};

mod config;
pub(super) use config::{external_config, ExternalConfig};
const JOBS: usize = 4;
const CHECKOUTS: usize = 64;
const INDEX_CHECKOUTS: usize = 16;
const INDEX_PATHS: usize = 1_600_000;
const HISTORIES_PER_CHECKOUT: usize = 16;
// The ends of work reads that are remembered longer than their answers.
const WORK_READS: usize = 1024;
// A list of worktrees read where the ref store has no witness on disk is
// used for this long.
const UNSTAMPED_KEPT: Duration = Duration::from_secs(2);
const JOB_LIMIT: Duration = Duration::from_secs(30);
// A failed history read is a file's answer for this long, so a retry does
// not start the same failing read again at once.
const FAILED_HISTORY_KEPT: Duration = Duration::from_secs(30);
// A path list serves every search of its checkout, so one failed read must
// not hold them all up for that long. The same holds for the checkout's facts,
// its landed commits and a commit's change. This outlasts the time a client
// takes to ask again, so a failure after its request's hold still reaches it.
pub(super) const FAILED_READ_KEPT: Duration = Duration::from_secs(2);
// A name search reads working text, which changes without a stamp: its
// answer serves this long after it was read.
const FIND_KEPT: Duration = Duration::from_secs(10);
// The count polls every 15 seconds. Allow three seconds for scheduling.
const COUNT_LEASE: Duration = Duration::from_secs(18);
const LIST_FRESH_FOR: Duration = Duration::from_secs(2);
const WAITER_LEASE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(2);
const METADATA_LIMIT: u64 = 128 * 1024 * 1024;

#[derive(Clone, Default)]
pub(in crate::api::named_files) struct Lane {
    state: Arc<Mutex<State>>,
    resolving: Arc<ResolverPool>,
    requests: Arc<Requests>,
    confirming: Arc<AtomicUsize>,
    pub(super) searches: Arc<Searches>,
    pub(super) cards: Arc<Cards>,
    pub(super) trackers: Arc<super::issue_tracker::Trackers>,
    pub(super) commit_bytes: Arc<super::commit_files::BytesCache>,
}

#[derive(Default)]
struct State {
    running: usize,
    checkouts: HashMap<PathBuf, Checkout>,
    work_queue: VecDeque<Arc<Flight>>,
    foreground_queue: VecDeque<Arc<Flight>>,
    work_reads: HashMap<PathBuf, WorkRead>,
}

/// When a work read of a checkout last ended. This outlives the answer, so a
/// checkout whose answer had to make room is not taken for one never read.
struct WorkRead {
    repo: Repository,
    listing: Arc<Listing>,
    finished: Instant,
    clean: bool,
}

#[derive(Default)]
struct Checkout {
    running: Option<Arc<Flight>>,
    waiting: VecDeque<Arc<Flight>>,
    kept: VecDeque<Kept>,
    used: Option<Instant>,
    index_used: Option<Instant>,
    facts: Option<CheckoutFacts>,
    last_listed: Option<Kept>,
    work_header: Option<KeptWorkHeader>,
}

/// A checkout's facts as the last whole-checkout comparison read them, with
/// the inputs they were read from.
#[derive(Clone)]
struct CheckoutFacts {
    repo: Repository,
    stamp: CheckoutFactsStamp,
    checkout: ChangeCheckout,
}

impl CheckoutFacts {
    fn valid(self, repo: &Repository) -> Option<ChangeCheckout> {
        (self.repo == *repo && CheckoutFactsStamp::read(repo).as_ref() == Some(&self.stamp))
            .then_some(self.checkout)
    }
}

impl Checkout {
    fn kept_paths(&self, repo: &Repository, stamp: index::Stamp) -> Option<&Ready> {
        self.kept
            .iter()
            .rev()
            .find(|entry| {
                entry.repo == *repo
                    && entry.query == Query::Index(stamp)
                    && matches!(entry.ready.answer.as_ref(), Answer::Indexed(_))
            })
            .map(|entry| &entry.ready)
    }

    fn paths(&mut self, repo: &Repository, stamp: index::Stamp) -> Option<Ready> {
        let ready = self.kept_paths(repo, stamp)?.clone();
        self.index_used = Some(Instant::now());
        Some(ready)
    }

    fn full_list(&self, work: &Work) -> Option<&Ready> {
        self.kept.iter().rev().find_map(|entry| {
            (entry.repo == work.repo
                && Arc::ptr_eq(&entry.listing, &work.listing)
                && entry.query.is_list()
                && !entry.query.count_only()
                && matches!(entry.ready.answer.as_ref(), Answer::Listed(_)))
            .then_some(&entry.ready)
        })
    }
}

#[derive(Clone)]
struct Kept {
    repo: Repository,
    query: Query,
    listing: Arc<Listing>,
    ready: Ready,
}

struct KeptWorkHeader {
    repo: Repository,
    listing: Arc<Listing>,
    value: (WorkCheckout, Option<u64>),
}

#[derive(Default)]
pub(super) struct WorkEvidence {
    pub(super) latest: Option<Ready>,
    pub(super) listed: Option<Ready>,
    pub(super) header: Option<(WorkCheckout, Option<u64>)>,
    running_header: Option<(WorkCheckout, Option<u64>)>,
    /// When the last work read ended. A list or count for another request
    /// does not look at the change times, so it does not count as one.
    pub(super) work_read: Option<Instant>,
    work_clean: bool,
    work_changed_ms: Option<u64>,
}

impl WorkEvidence {
    /// Whether the last read refused the checkout. A refused checkout is
    /// not shown and takes no section's place.
    pub(super) fn refused(&self) -> bool {
        self.latest
            .as_ref()
            .is_some_and(|ready| matches!(ready.answer.as_ref(), Answer::RepositoryRefused))
    }

    /// Whether another request has found changes since a work read found
    /// none. They have no change time until the next work read.
    pub(super) fn newly_changed(&self) -> bool {
        self.work_clean
            && self.latest.as_ref().is_some_and(
                |ready| matches!(ready.answer.as_ref(), Answer::Listed(report) if report.total > 0),
            )
    }

    /// Whether the last read found changes, withheld files or commits ahead
    /// of the default branch. Only a work read counts commits, so its number
    /// stands for as long as the branch is the same.
    pub(super) fn holds_work(&self) -> bool {
        let Some(Answer::Listed(report)) = self.latest.as_ref().map(|ready| ready.answer.as_ref())
        else {
            return false;
        };
        report.total > 0
            || report.hidden > 0
            || self.header.as_ref().is_some_and(|(work, ahead)| {
                work.checkout == report.checkout && ahead.is_some_and(|count| count > 0)
            })
    }

    /// When the checkout last changed. Only a work read looks at the times,
    /// so a later list or count of its changes leaves the last one standing
    /// for as long as the checkout holds any work.
    pub(super) fn changed_ms(&self) -> Option<u64> {
        let Answer::Listed(report) = self.latest.as_ref()?.answer.as_ref() else {
            return None;
        };
        report
            .changed_ms
            .or(self.work_changed_ms.filter(|_| self.holds_work()))
    }

    pub(super) fn display_header(
        &self,
        in_flight: Option<&(WorkCheckout, Option<u64>)>,
    ) -> Option<(WorkCheckout, Option<u64>)> {
        let latest = self.latest.as_ref();
        let read_header = latest.and_then(|ready| ready.work_header.as_ref());
        let held = read_header
            .or(self.header.as_ref())
            .or(in_flight)
            .or(self.running_header.as_ref())?;
        let listing = latest
            .filter(|ready| matches!(ready.answer.as_ref(), Answer::Listed(_)))
            .or_else(|| {
                if read_header.is_none() {
                    self.listed.as_ref()
                } else {
                    None
                }
            });
        let Some(listing) = listing else {
            return Some(held.clone());
        };
        let Answer::Listed(report) = listing.answer.as_ref() else {
            return Some(held.clone());
        };
        // The repository label identifies the layout. The branch fields and
        // ahead count describe the particular read supplying the numbers.
        let ahead = listing
            .work_header
            .as_ref()
            .filter(|(work, _)| work.checkout == report.checkout)
            .and_then(|(_, ahead)| *ahead)
            .or_else(|| report.checkout.on_default.then_some(0));
        Some((
            WorkCheckout {
                repo: held.0.repo.clone(),
                checkout: report.checkout.clone(),
            },
            ahead,
        ))
    }
}

#[derive(Clone)]
pub(super) struct Ready {
    pub(super) answer: Arc<Answer>,
    pub(super) finished: Instant,
    pub(super) work_header: Option<(WorkCheckout, Option<u64>)>,
    pub(super) count_only: bool,
}

pub(super) struct Submission {
    pub(super) kept: Option<Ready>,
    pub(super) flight: Option<Arc<Flight>>,
    pub(super) joined: bool,
}

pub(super) struct Flight {
    work: Work,
    pub(super) started: Instant,
    pub(super) reclaimed_confirmation: bool,
    cancelled: AtomicBool,
    result: Mutex<Option<Ready>>,
    waiters: Mutex<Vec<(Weak<PaneFiles>, Instant)>>,
    index_waiters: Mutex<Vec<(Weak<PaneFiles>, Instant)>>,
    ready: Condvar,
    checkout: OnceLock<ChangeCheckout>,
    work_header: OnceLock<(WorkCheckout, Option<u64>)>,
}

/// Whether a lease still runs and its pane is still open.
fn still_waits((pane, until): &(Weak<PaneFiles>, Instant)) -> bool {
    *until > Instant::now() && pane.upgrade().is_some_and(|pane| !pane.is_retired())
}

impl Flight {
    fn new(work: Work) -> Self {
        let waiters = Mutex::new(vec![(work.owner.clone(), Self::lease_end(&work.query))]);
        Self {
            work,
            started: Instant::now(),
            reclaimed_confirmation: false,
            cancelled: AtomicBool::new(false),
            result: Mutex::default(),
            waiters,
            index_waiters: Mutex::default(),
            ready: Condvar::new(),
            checkout: OnceLock::new(),
            work_header: OnceLock::new(),
        }
    }

    fn finish(&self, ready: Ready) {
        *self.result.lock().unwrap_or_else(PoisonError::into_inner) = Some(ready);
        self.ready.notify_all();
    }

    fn abandon(&self) {
        self.finish(Ready {
            answer: Arc::new(Answer::Superseded),
            finished: Instant::now(),
            work_header: None,
            count_only: self.work.query.count_only(),
        });
    }

    fn lease_end(query: &Query) -> Instant {
        let lease = if query.count_only() {
            COUNT_LEASE
        } else {
            WAITER_LEASE
        };
        Instant::now() + lease
    }

    pub(super) fn renew(&self, work: &Work) {
        let mut waiters = self.waiters.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        waiters.retain(|(_, until)| *until > now);
        let deadline = Self::lease_end(&work.query);
        // A list and count may share a flight. Keep the latest expiration
        // among the requests from this pane.
        if let Some((_, until)) = waiters
            .iter_mut()
            .find(|(owner, _)| owner.ptr_eq(&work.owner))
        {
            *until = (*until).max(deadline);
        } else {
            waiters.push((work.owner.clone(), deadline));
        }
    }

    /// Takes `owner`'s lease off this flight. A flight no pane wants stops
    /// at its next check, and its git with it.
    pub(super) fn withdraw(&self, owner: &Weak<PaneFiles>) {
        self.waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(waiter, _)| !waiter.ptr_eq(owner));
    }

    /// Whether no other pane's request still waits for this flight.
    fn waits_only_for(&self, owner: &Weak<PaneFiles>) -> bool {
        self.waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .all(|waiter| waiter.0.ptr_eq(owner) || !still_waits(waiter))
    }

    fn wanted(&self) -> bool {
        if self.cancelled.load(Ordering::Acquire)
            || matches!(self.work.query, Query::NamedBatch { deadline, .. } if Instant::now() >= deadline)
        {
            return false;
        }
        let live = |waiters: &Mutex<Vec<(Weak<PaneFiles>, Instant)>>| {
            waiters
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(still_waits)
        };
        match &self.work.query {
            Query::WorkSearch(job) => {
                (job.wanted() && live(&self.waiters)) || live(&self.index_waiters)
            }
            _ => live(&self.waiters),
        }
    }

    fn keep_queued(&self) -> bool {
        if self.wanted() {
            true
        } else {
            self.abandon();
            false
        }
    }

    fn confirms_names(&self) -> bool {
        matches!(self.work.query, Query::NamedBatch { .. })
    }

    pub(super) fn wait(&self, remaining: Duration) -> Option<Ready> {
        let result = self.result.lock().unwrap_or_else(PoisonError::into_inner);
        self.ready
            .wait_timeout_while(result, remaining, |result| result.is_none())
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .clone()
    }

    pub(super) fn checkout(&self) -> Option<&ChangeCheckout> {
        self.checkout.get()
    }

    pub(super) fn is_work_list(&self) -> bool {
        matches!(self.work.query, Query::WorkList { .. })
    }

    pub(super) fn work_header(&self) -> Option<&(WorkCheckout, Option<u64>)> {
        self.work_header.get()
    }
}

// A pane can start a follow-up disk judgment while formatting the
// response. Keep its slot until both the request and the judgment end.
#[derive(Default, Debug)]
pub(in crate::api::named_files) struct PaneResolvers {
    slot: Mutex<Option<PaneSlot>>,
    done: Condvar,
}

#[derive(Debug)]
struct PaneSlot {
    _permit: ResolverPermit,
    request: bool,
    helper: bool,
}

struct Claim {
    owner: Arc<PaneResolvers>,
    helper: bool,
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut held = self
            .owner
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = held.as_mut() {
            if self.helper {
                slot.helper = false;
            } else {
                slot.request = false;
            }
            if !slot.request && !slot.helper {
                *held = None;
                self.owner.done.notify_all();
            }
        }
    }
}

impl PaneResolvers {
    fn claim(
        self: &Arc<Self>,
        lane: &Lane,
        local: impl FnOnce() -> bool,
        request_deadline: Option<Instant>,
    ) -> Option<Claim> {
        let mut held = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(deadline) = request_deadline {
            // A tree level can still be on disk after its resolver returned.
            // Only a new request waits. A helper can share its request's slot.
            held = self
                .done
                .wait_timeout_while(held, super::remaining(deadline), |held| held.is_some())
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            if held.is_some() {
                return None;
            }
        }
        let helper = request_deadline.is_none();
        if let Some(slot) = held.as_mut() {
            if slot.helper {
                return None;
            }
            slot.helper = true;
        } else {
            let limit = if local() { JOBS } else { JOBS - 1 };
            let permit = lane.resolving.claim(limit, request_deadline)?;
            *held = Some(PaneSlot {
                _permit: permit,
                request: !helper,
                helper,
            });
        }
        Some(Claim {
            owner: self.clone(),
            helper,
        })
    }
}

#[derive(Default)]
struct Requests {
    active: Mutex<HashSet<String>>,
    done: Condvar,
}

pub(super) struct PaneRequest {
    deadline: Instant,
    lane: Lane,
    id: String,
    pane: String,
    api: crate::api::ApiRequestSender,
    listing: Arc<Listing>,
}

struct PendingPane(Arc<Requests>, String);
impl Drop for PendingPane {
    fn drop(&mut self) {
        self.0
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.1);
        self.0.done.notify_all();
    }
}

impl PaneRequest {
    pub(super) fn resolve<T: Send + 'static>(
        self,
        prepare: impl FnOnce(super::Context, Arc<Listing>) -> Result<T, super::PrepareError>
            + Send
            + 'static,
    ) -> Option<std::sync::mpsc::Receiver<Result<T, super::PrepareError>>> {
        let deadline = self.deadline;
        self.resolve_with(
            move |context, base| Ok((context.listing(base), (), deadline)),
            move |context, listing, (), _| prepare(context, listing),
        )
    }

    pub(super) fn resolve_with<T: Send + 'static, S>(
        self,
        scope: impl FnOnce(
                &super::Context,
                &Arc<Listing>,
            ) -> Result<(Arc<Listing>, S, Instant), super::PrepareError>
            + Send
            + 'static,
        prepare: impl FnOnce(super::Context, Arc<Listing>, S, Instant) -> Result<T, super::PrepareError>
            + Send
            + 'static,
    ) -> Option<std::sync::mpsc::Receiver<Result<T, super::PrepareError>>> {
        use super::PrepareError;
        let (send, receive) = std::sync::mpsc::channel();
        let pending = {
            let requests = &self.lane.requests;
            let active = requests
                .active
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // Wait on the caller's thread, before taking a slot. Each request
            // still looks up the pane anew once its predecessor finishes.
            let (mut active, _) = requests
                .done
                .wait_timeout_while(active, super::remaining(self.deadline), |jobs| {
                    jobs.contains(&self.pane)
                })
                .unwrap_or_else(PoisonError::into_inner);
            if Instant::now() >= self.deadline || !active.insert(self.pane.clone()) {
                let _ = send.send(Err(PrepareError::Pending));
                return Some(receive);
            }
            PendingPane(self.lane.requests.clone(), self.pane.clone())
        };
        // Bound app lookups as before, but release the slot before
        // waiting for any disk probe. The per-pane guard stays in force.
        let Some(lookup) = self.lane.resolving.claim(JOBS, Some(self.deadline)) else {
            let _ = send.send(Err(PrepareError::Pending));
            return Some(receive);
        };
        crate::thread_spawn::spawn_named("herdr-change-checkout", move || {
            let result = (|| {
                let mut context = super::lookup_pane(self.id, self.pane, &self.api)?;
                drop(lookup);
                context.reach.deadline = Some(self.deadline);
                let table = context
                    .table
                    .upgrade()
                    .ok_or(PrepareError::Error("pane_not_found"))?;
                let (scoped, selected, deadline) = scope(&context, &self.listing)?;
                if context.reach.partial() && context.working_folder().is_none() {
                    return Err(PrepareError::Pending);
                }
                // Two spellings can name the same live pane.
                let _slot = table
                    .resolving
                    .claim(
                        &self.lane,
                        || {
                            self.listing
                                .policy
                                .get()
                                .is_some_and(|snapshot| context.reach.local_to(&snapshot.policy))
                        },
                        Some(deadline),
                    )
                    .ok_or(PrepareError::Pending)?;
                let changing = context.reach.changing();
                let checks = super::repository::Checks::until(deadline);
                let result = prepare(context, scoped, selected, deadline);
                if checks.incomplete() || (changing && result.is_err()) {
                    return Err(PrepareError::Pending);
                }
                result
            })();
            drop(pending);
            let _ = send.send(result);
        })
        .ok()?;
        Some(receive)
    }
}

#[derive(Debug, Default)]
struct ResolverPool {
    deadlines: Mutex<Vec<Instant>>,
    released: Condvar,
}

#[derive(Debug)]
struct ResolverPermit(Arc<ResolverPool>, Instant);

impl Drop for ResolverPermit {
    fn drop(&mut self) {
        let mut held = self
            .0
            .deadlines
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = held.iter().position(|deadline| *deadline == self.1) {
            held.swap_remove(index);
        }
        self.0.released.notify_all();
    }
}

impl ResolverPool {
    fn claim(self: &Arc<Self>, limit: usize, deadline: Option<Instant>) -> Option<ResolverPermit> {
        let mut held = self
            .deadlines
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while held.len() >= limit {
            // Helpers never queue. A foreground request can use the
            // remainder of its hold while another request finishes.
            let until = deadline?.min(*held.iter().max()?);
            let wait = until.checked_duration_since(Instant::now())?;
            held = self
                .released
                .wait_timeout(held, wait)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        let now = Instant::now();
        let until = deadline.unwrap_or(now + super::HOLD);
        if now >= until {
            return None;
        }
        held.push(until);
        Some(ResolverPermit(self.clone(), until))
    }
}

#[derive(Debug)]
pub(super) struct ConfirmationSlot(Arc<AtomicUsize>);

impl Drop for ConfirmationSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

impl Lane {
    pub(super) fn confirmation_slot(&self) -> Option<ConfirmationSlot> {
        let limit = JOBS * 2;
        #[cfg(debug_assertions)]
        let limit = std::env::var("HERDR_TEST_CONFIRMATION_SLOTS")
            .ok()
            .and_then(|limit| limit.parse().ok())
            .filter(|&test_limit| (1..=limit).contains(&test_limit))
            .unwrap_or(limit);
        self.confirming
            .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |active| {
                (active < limit).then_some(active + 1)
            })
            .ok()
            .map(|_| ConfirmationSlot(self.confirming.clone()))
    }

    pub(super) fn discard_hunks_answer(&self, root: &Path, ready: &Ready) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = state.checkouts.get_mut(root) {
            entry.kept.retain(|item| {
                !matches!(item.query, Query::Hunks(_))
                    || !Arc::ptr_eq(&item.ready.answer, &ready.answer)
            });
        }
    }

    pub(super) fn changed_list(&self, repo: &Repository, listing: &Arc<Listing>) -> Option<Ready> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .checkouts
            .get(&repo.root)?
            .kept
            .iter()
            .rev()
            .find_map(|item| {
                (item.repo == *repo
                    && Arc::ptr_eq(listing, &item.listing)
                    && item.query.is_list()
                    && !item.query.count_only()
                    && matches!(item.ready.answer.as_ref(), Answer::Listed(_)))
                .then(|| item.ready.clone())
            })
    }

    /// The kept answer of the last count or list of this checkout, without
    /// starting a refresh.
    pub(super) fn kept_count(&self, repo: &Repository, listing: &Arc<Listing>) -> Option<Ready> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .checkouts
            .get(&repo.root)?
            .kept
            .iter()
            .rev()
            .find_map(|item| {
                (item.repo == *repo && Arc::ptr_eq(listing, &item.listing) && item.query.is_list())
                    .then(|| item.ready.clone())
            })
    }

    pub(super) fn kept_worktrees(&self, repo: &Repository) -> Option<Ready> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .checkouts
            .get(&repo.root)?
            .kept
            .iter()
            .rev()
            .find_map(|kept| {
                (kept.repo == *repo && matches!(kept.query, Query::Worktrees(_)))
                    .then(|| kept.ready.clone())
            })
    }

    pub(super) fn work_evidence(&self, repo: &Repository, listing: &Arc<Listing>) -> WorkEvidence {
        let listing = repo.work_listing(listing);
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let work_read = state
            .work_reads
            .get(&repo.root)
            .filter(|read| read.repo == *repo && Arc::ptr_eq(listing, &read.listing));
        let work_clean = work_read.is_some_and(|read| read.clean);
        let work_read = work_read.map(|read| read.finished);
        let Some(slot) = state.checkouts.get(&repo.root) else {
            return WorkEvidence {
                work_read,
                work_clean,
                ..WorkEvidence::default()
            };
        };
        let matches = |item: &Kept| item.repo == *repo && Arc::ptr_eq(listing, &item.listing);
        WorkEvidence {
            work_read,
            work_clean,
            latest: slot
                .kept
                .iter()
                .rev()
                .find(|item| item.query.is_list() && matches(item))
                .map(|item| item.ready.clone()),
            listed: slot
                .last_listed
                .as_ref()
                .filter(|item| matches(item))
                .map(|item| item.ready.clone()),
            header: slot
                .work_header
                .as_ref()
                .filter(|item| item.repo == *repo && Arc::ptr_eq(listing, &item.listing))
                .map(|item| item.value.clone()),
            running_header: slot
                .running
                .as_ref()
                .filter(|flight| {
                    matches!(flight.work.query, Query::WorkList { .. })
                        && flight.work.repo == *repo
                        && Arc::ptr_eq(listing, &flight.work.listing)
                })
                .and_then(|flight| flight.work_header())
                .cloned(),
            work_changed_ms: slot
                .kept
                .iter()
                .rev()
                .filter(|item| matches!(item.query, Query::WorkList { .. }) && matches(item))
                .find_map(|item| match item.ready.answer.as_ref() {
                    Answer::Listed(report) => Some(report.changed_ms),
                    _ => None,
                })
                .flatten(),
        }
    }

    pub(super) fn list_in_progress(&self, repo: &Repository, listing: &Arc<Listing>) -> bool {
        let listing = repo.work_listing(listing);
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .checkouts
            .get(&repo.root)
            .into_iter()
            .flat_map(|entry| entry.running.iter().chain(&entry.waiting))
            .chain(&state.work_queue)
            .chain(&state.foreground_queue)
            .any(|flight| {
                flight.work.repo == *repo
                    && flight.work.query.is_list()
                    && Arc::ptr_eq(&flight.work.listing, listing)
                    && flight.wanted()
            })
    }

    /// Makes room for one question over the checkouts `asked`, before its
    /// jobs are queued. Each commit confirmation that holds one of them ends,
    /// and when every place is still taken, one spare job does. The jobs of
    /// the question share the queue and need no further place.
    pub(super) fn make_way(&self, asked: &HashSet<&Path>) {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let asked = |root: &Path| asked.contains(root);
        for job in state.running_jobs() {
            if job.confirms_names() && asked(&job.work.repo.root) {
                job.cancelled.store(true, Ordering::Release);
            }
        }
        if state.running_jobs().filter(|job| job.wanted()).count() >= JOBS {
            if let Some(job) = state.spare_job(asked) {
                job.cancelled.store(true, Ordering::Release);
            }
        }
    }

    pub(super) fn queue_foreground(&self, work: Work) -> Option<Arc<Flight>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.foreground_queue.retain(|flight| flight.keep_queued());
        if state.foreground_queue.len() >= 256 {
            return None;
        }
        let flight = Arc::new(Flight::new(work));
        state.foreground_queue.push_back(flight.clone());
        drop(state);
        self.start_queued();
        Some(flight)
    }

    pub(super) fn holds_paths(&self, repo: &Repository, stamp: index::Stamp) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .checkouts
            .get(&repo.root)
            .and_then(|entry| entry.kept_paths(repo, stamp))
            .is_some()
    }

    pub(super) fn queue_work(&self, mut work: Work) -> Option<Arc<Flight>> {
        work.listing = work.repo.work_listing(&work.listing).clone();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.work_queue.retain(|flight| flight.wanted());
        let current = state
            .checkouts
            .get(&work.repo.root)
            .and_then(|slot| slot.running.as_ref());
        if let Some(existing) = current
            .into_iter()
            .chain(&state.work_queue)
            .find(|job| job.wanted() && job.work.covers(&work))
        {
            existing.renew(&work);
            return Some(existing.clone());
        }
        // A list answers the count this pane asked for as well, so a count
        // that has not started gives up its place in the queue.
        let count = state
            .work_queue
            .iter()
            .position(|job| work.covers(&job.work) && job.waits_only_for(&work.owner));
        if count.is_none() && state.work_queue.len() >= 256 {
            return None;
        }
        let reclaimed_confirmation = if matches!(work.query, Query::WorkList { .. }) {
            let same_checkout = current.filter(|flight| flight.confirms_names());
            let exhausted = state.running + super::checkouts::COUNT_RESERVE >= JOBS;
            let reclaim = exhausted
                .then(|| {
                    state
                        .checkouts
                        .values()
                        .filter_map(|slot| slot.running.as_ref())
                        .find(|flight| flight.confirms_names() && flight.wanted())
                })
                .flatten();
            if let Some(flight) = same_checkout.or(reclaim) {
                flight.cancelled.store(true, Ordering::Release);
                true
            } else {
                false
            }
        } else {
            false
        };
        let mut flight = Flight::new(work);
        flight.reclaimed_confirmation = reclaimed_confirmation;
        let place = count.unwrap_or(state.work_queue.len());
        if let Some(count) = count.and_then(|index| state.work_queue.remove(index)) {
            flight.reclaimed_confirmation |= count.reclaimed_confirmation;
            count.abandon();
        }
        let flight = Arc::new(flight);
        state.work_queue.insert(place, flight.clone());
        drop(state);
        self.start_queued();
        Some(flight)
    }

    fn start_queued(&self) {
        loop {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.running >= JOBS {
                return;
            }
            let spare = state.running + super::checkouts::COUNT_RESERVE < JOBS;
            state.foreground_queue.retain(|flight| flight.keep_queued());
            state.work_queue.retain(|flight| flight.wanted());
            let idle = |flight: &Arc<Flight>| {
                state
                    .checkouts
                    .get(&flight.work.repo.root)
                    .is_none_or(|slot| slot.running.is_none())
            };
            let foreground = state.foreground_queue.iter().position(idle);
            // A requested work listing can borrow a free slot while the
            // confirmation it displaced is being reaped. Keep checkout
            // serialization and the ceiling of four running Git jobs.
            let work = state
                .work_queue
                .iter()
                .position(|flight| {
                    !flight.confirms_names()
                        && idle(flight)
                        && (spare || flight.reclaimed_confirmation)
                })
                .or_else(|| {
                    spare
                        .then(|| state.work_queue.iter().position(idle))
                        .flatten()
                });
            let next = foreground
                .and_then(|index| state.foreground_queue.remove(index))
                .or_else(|| work.and_then(|index| state.work_queue.remove(index)));
            let Some(flight) = next else {
                return;
            };
            let root = flight.work.repo.root.clone();
            state.make_room(&root);
            state.checkouts.entry(root.clone()).or_default().running = Some(flight);
            state.running += 1;
            drop(state);
            let slot = CheckoutSlot {
                lane: self.clone(),
                root,
                armed: true,
            };
            let _ = crate::thread_spawn::spawn_named("herdr-git-changes", move || slot.run());
        }
    }

    /// The checkout's kept facts, when the inputs they were read from have
    /// not changed since.
    pub(super) fn known_checkout(&self, repo: &Repository) -> Option<ChangeCheckout> {
        let facts = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.checkouts.get(&repo.root)?.facts.clone()?
        };
        facts.valid(repo)
    }

    pub(super) fn held_checkout(&self, repo: &Repository) -> Option<ChangeCheckout> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = state.checkouts.get(&repo.root)?;
        entry
            .facts
            .as_ref()
            .filter(|facts| facts.repo == *repo)
            .map(|facts| facts.checkout.clone())
            .or_else(|| {
                entry
                    .kept
                    .iter()
                    .rev()
                    .filter(|kept| kept.repo == *repo)
                    .find_map(|kept| {
                        let Answer::Indexed(index) = kept.ready.answer.as_ref() else {
                            return None;
                        };
                        index.checkout.clone()
                    })
            })
    }

    pub(super) fn pane_request(
        &self,
        id: &str,
        pane: &str,
        api: &crate::api::ApiRequestSender,
        listing: &Arc<Listing>,
        deadline: Instant,
    ) -> PaneRequest {
        PaneRequest {
            deadline,
            lane: self.clone(),
            id: id.to_owned(),
            pane: pane.to_owned(),
            api: api.clone(),
            listing: listing.clone(),
        }
    }

    pub(in crate::api::named_files) fn resolve_disk<T: Send + 'static>(
        &self,
        pane: &PaneFiles,
        local: bool,
        prepare: impl FnOnce() -> T + Send + 'static,
    ) -> Option<std::sync::mpsc::Receiver<T>> {
        let slot = pane.resolving.claim(self, || local, None)?;
        let (send, receive) = std::sync::mpsc::channel();
        crate::thread_spawn::spawn_named("herdr-change-checkout", move || {
            let result = prepare();
            drop(slot);
            let _ = send.send(result);
        })
        .ok()?;
        Some(receive)
    }

    pub(super) fn submit(&self, work: Work) -> Option<Submission> {
        self.submit_with_cache(work, true, 0)
    }

    pub(super) fn submit_uncached(&self, work: Work) -> Option<Submission> {
        self.submit_with_cache(work, false, 0)
    }

    /// Joins a job that covers `work`, or starts one only while `reserve` of
    /// the lane's slots stay free for other requests.
    pub(super) fn submit_spare(&self, work: Work, reserve: usize) -> Option<Submission> {
        self.submit_with_cache(work, true, reserve)
    }

    fn submit_with_cache(&self, work: Work, read_kept: bool, reserve: usize) -> Option<Submission> {
        let root = work.repo.root.clone();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let full = state.running + reserve >= JOBS;
        let spare_job = (full && reserve == 0)
            .then(|| state.spare_job(|other| other == root))
            .flatten();
        let read_again_soon = matches!(
            work.query,
            Query::Index(_) | Query::Identify | Query::Landed { .. }
        );
        let failure_kept = if read_again_soon {
            FAILED_READ_KEPT
        } else {
            FAILED_HISTORY_KEPT
        };
        let mut kept = None;
        if let Some(entry) = state.checkouts.get_mut(&root) {
            entry.used = Some(Instant::now());
            kept = entry
                .kept
                .iter()
                .rev()
                .find(|item| {
                    // The checkout's facts are kept apart, with the inputs
                    // they were read from: a kept report never stands in for
                    // facts that failed that check. A running one does. Of
                    // the question itself, only a failure is kept.
                    read_kept
                        && (work.query != Query::Identify || item.query == Query::Identify)
                        && item.repo == work.repo
                        && (work.query.is_catalog() || Arc::ptr_eq(&item.listing, &work.listing))
                        && (!read_again_soon
                            || !matches!(
                                item.ready.answer.as_ref(),
                                Answer::GitFailed(_) | Answer::RepositoryRefused
                            )
                            || Arc::ptr_eq(&item.listing, &work.listing))
                        && item.query.covers(&work.query)
                        && (!item.query.is_catalog()
                            || !matches!(
                                item.ready.answer.as_ref(),
                                Answer::GitFailed(_) | Answer::RepositoryRefused
                            )
                            || item.ready.finished.elapsed() < failure_kept)
                        && (item.query != Query::Worktrees(None)
                            || item.ready.finished.elapsed() < UNSTAMPED_KEPT)
                        && (!matches!(item.query, Query::Find(_))
                            || item.ready.finished.elapsed() < FIND_KEPT)
                })
                .map(|item| item.ready.clone());
            if let (Some(path), Some(ready), Some(list)) =
                (work.query.path(), kept.as_ref(), entry.full_list(&work))
            {
                // A new report can move the base without changing the
                // working file's version. Discard an older answer unless
                // the report confirms it still describes the same change.
                if list.finished > ready.finished {
                    let matches = match list.answer.as_ref() {
                        Answer::Listed(report) => report.rows.iter().any(|row| {
                            row.target.path == path
                                && row
                                    .hash
                                    .as_deref()
                                    .is_some_and(|hash| ready.answer.change_hash() == Some(hash))
                        }),
                        _ => false,
                    };
                    if !matches {
                        kept = None;
                    }
                }
            }
            if let (Query::Hunks(_), Some(ready)) = (&work.query, kept.as_ref()) {
                // A retry may claim an undelivered result. The caller
                // checks its inputs before serving it or submitting again.
                entry
                    .kept
                    .retain(|item| !Arc::ptr_eq(&item.ready.answer, &ready.answer));
                return Some(Submission {
                    kept,
                    flight: None,
                    joined: false,
                });
            }
            let per_pane = work.query.newest_of_pane_wins();
            if per_pane {
                // Withdraw other questions of this kind even when the newest
                // one already has an answer or can join an existing job.
                let obsolete =
                    |job: &Flight| job.work.query.same_kind(&work.query) && !job.work.covers(&work);
                for job in entry.running.iter().chain(&entry.waiting) {
                    if obsolete(job) {
                        job.withdraw(&work.owner);
                    }
                }
                entry.waiting.retain(|waiting| {
                    if obsolete(waiting) && !waiting.wanted() {
                        waiting.abandon();
                        return false;
                    }
                    true
                });
            }
            if kept.as_ref().is_some_and(|ready| {
                work.query.is_catalog()
                    || (matches!(work.query, Query::List { .. })
                        && ready.finished.elapsed() < LIST_FRESH_FOR)
            }) {
                if matches!(work.query, Query::Index(_)) {
                    entry.index_used = Some(Instant::now());
                }
                return Some(Submission {
                    kept,
                    flight: None,
                    joined: false,
                });
            }
            if let Some(existing) = entry
                .running
                .iter()
                .chain(&entry.waiting)
                .find(|job| !job.cancelled.load(Ordering::Acquire) && job.work.covers(&work))
            {
                existing.renew(&work);
                return Some(Submission {
                    kept,
                    flight: Some(existing.clone()),
                    joined: true,
                });
            }
            if let Some(running) = &entry.running {
                if matches!((&running.work.query, &work.query), (Query::WorkSearch(job), Query::Index(stamp))
                    if job.stamp == *stamp && running.wanted())
                {
                    // The rank can be withdrawn while another caller is still
                    // waiting for the tracked paths it is reading.
                    let mut waiters = running
                        .index_waiters
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if let Some((_, until)) = waiters
                        .iter_mut()
                        .find(|(owner, _)| owner.ptr_eq(&work.owner))
                    {
                        *until = Flight::lease_end(&work.query);
                    } else {
                        waiters.push((work.owner.clone(), Flight::lease_end(&work.query)));
                    }
                    let flight = Arc::new(Flight::new(work));
                    entry.waiting.push_back(flight.clone());
                    return Some(Submission {
                        kept,
                        flight: Some(flight),
                        joined: false,
                    });
                }
                if work.query.immutable_file() && entry.waiting.len() >= 256 {
                    return None;
                }
                let replace = reserve == 0
                    && (running.confirms_names()
                        || full && matches!(running.work.query, Query::WorkList { .. }));
                if full
                    && !replace
                    && spare_job.is_none()
                    && !running.work.query.same_kind(&work.query)
                    && work.query.path().is_none()
                {
                    return kept.map(|ready| Submission {
                        kept: Some(ready),
                        flight: None,
                        joined: false,
                    });
                }
                if replace {
                    running.cancelled.store(true, Ordering::Release);
                }
                if !per_pane && !work.query.immutable_file() {
                    if running.work.query.same_kind(&work.query) {
                        running.cancelled.store(true, Ordering::Release);
                    }
                    entry.waiting.retain(|waiting| {
                        if waiting.work.query.same_kind(&work.query) {
                            waiting.abandon();
                            return false;
                        }
                        true
                    });
                }
                let flight = Arc::new(Flight::new(work));
                entry.waiting.push_back(flight.clone());
                return Some(Submission {
                    kept,
                    flight: Some(flight),
                    joined: false,
                });
            }
        }
        if let Some(existing) = state
            .foreground_queue
            .iter()
            .find(|job| job.wanted() && job.work.covers(&work))
        {
            existing.renew(&work);
            return Some(Submission {
                kept,
                flight: Some(existing.clone()),
                joined: true,
            });
        }
        if full {
            if let Some(spare_job) = spare_job {
                // A foreground request can claim a slot held by a work read.
                // It can return pending while the lane stops that read.
                spare_job.cancelled.store(true, Ordering::Release);
                let flight = Arc::new(Flight::new(work));
                state.foreground_queue.push_back(flight.clone());
                return Some(Submission {
                    kept,
                    flight: Some(flight),
                    joined: false,
                });
            }
            return kept.map(|ready| Submission {
                kept: Some(ready),
                flight: None,
                joined: false,
            });
        }
        state.make_room(&root);
        let flight = Arc::new(Flight::new(work));
        state.checkouts.entry(root.clone()).or_default().running = Some(flight.clone());
        state.running += 1;
        drop(state);
        let slot = CheckoutSlot {
            lane: self.clone(),
            root,
            armed: true,
        };
        let spawn = crate::thread_spawn::spawn_named("herdr-git-changes", move || slot.run());
        if spawn.is_err() {
            return kept.map(|ready| Submission {
                kept: Some(ready),
                flight: None,
                joined: false,
            });
        }
        Some(Submission {
            kept,
            flight: Some(flight),
            joined: false,
        })
    }
}

impl State {
    fn running_jobs(&self) -> impl Iterator<Item = &Arc<Flight>> {
        self.checkouts
            .values()
            .filter_map(|slot| slot.running.as_ref())
    }

    /// The job to stop when a request someone waits for finds every place
    /// taken: one that holds a checkout it has `asked` for, or else a commit
    /// confirmation before a work read.
    fn spare_job(&self, asked: impl Fn(&Path) -> bool) -> Option<Arc<Flight>> {
        self.running_jobs()
            .filter(|job| job.wanted())
            .filter(|job| job.confirms_names() || matches!(job.work.query, Query::WorkList { .. }))
            .min_by_key(|job| (!asked(&job.work.repo.root), !job.confirms_names()))
            .cloned()
    }

    fn remember_work_read(&mut self, root: &Path, read: WorkRead) {
        if self.work_reads.len() >= WORK_READS && !self.work_reads.contains_key(root) {
            let oldest = self
                .work_reads
                .iter()
                .min_by_key(|(_, read)| read.finished)
                .map(|(path, _)| path.clone());
            if let Some(oldest) = oldest {
                self.work_reads.remove(&oldest);
            }
        }
        self.work_reads.insert(root.to_owned(), read);
    }

    fn make_room(&mut self, root: &Path) {
        if self.checkouts.len() >= checkouts_kept() && !self.checkouts.contains_key(root) {
            let oldest = self
                .checkouts
                .iter()
                .filter(|(_, entry)| entry.running.is_none())
                .min_by_key(|(_, entry)| (entry.index_used.is_some(), entry.used))
                .map(|(path, _)| path.clone());
            if let Some(oldest) = oldest {
                self.checkouts.remove(&oldest);
            }
        }
    }
}

fn checkouts_kept() -> usize {
    // Lets a test reach the bound with a handful of checkouts.
    #[cfg(debug_assertions)]
    if let Some(kept) = std::env::var("HERDR_TEST_KEPT_CHECKOUTS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
    {
        return kept.clamp(1, CHECKOUTS);
    }
    CHECKOUTS
}

struct CheckoutSlot {
    lane: Lane,
    root: PathBuf,
    armed: bool,
}

impl CheckoutSlot {
    fn run(mut self) {
        loop {
            let work = {
                let mut state = self
                    .lane
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                state.checkouts.get_mut(&self.root).and_then(|entry| {
                    let flight = entry.running.clone()?;
                    let list = entry.full_list(&flight.work).cloned();
                    let stamp = match &flight.work.query {
                        Query::Index(stamp) => Some(*stamp),
                        Query::WorkSearch(job) => Some(job.stamp),
                        _ => None,
                    };
                    let indexed = stamp.and_then(|stamp| entry.paths(&flight.work.repo, stamp));
                    Some((flight, list, entry.facts.clone(), indexed))
                })
            };
            let Some((flight, list, facts, indexed)) = work else {
                return;
            };
            let git = Git {
                flight: &flight,
                commit_bytes: &self.lane.commit_bytes,
                deadline: match flight.work.query {
                    Query::NamedBatch { deadline, .. } => deadline,
                    Query::WorkSearch(_) => Instant::now() + work_search_job_limit(),
                    _ => Instant::now() + JOB_LIMIT,
                },
                // Commit-file requests have compared the current repository
                // with the same layout Git reported when it gave the id.
                // The spawn still rechecks every pinned location on disk.
                layout_checked: Cell::new(flight.work.query.immutable_file()),
                list,
                known: facts.and_then(|facts| facts.valid(&flight.work.repo)),
                learned: RefCell::new(None),
            };
            let checks = super::repository::Checks::until(git.deadline);
            let mut fetched = None;
            let answer = if !flight.wanted() {
                Arc::new(Answer::Superseded)
            } else {
                match (&flight.work.query, indexed) {
                    (Query::WorkSearch(job), indexed) => {
                        Arc::new(job.run(&flight.work, &git, indexed, &mut fetched))
                    }
                    (Query::Index(_), Some(ready)) => {
                        if let Some(checkout) = git.known_checkout() {
                            git.publish_checkout(checkout);
                            ready.answer
                        } else {
                            let start = Instant::now();
                            match flight.work.identify_index(&git) {
                                Ok(_) => ready.answer,
                                Err(error) => Arc::new(flight.work.listing.policy.get().map_or(
                                    Answer::Superseded,
                                    |policy| {
                                        flight.work.checked_answer(
                                            Err(error),
                                            &policy.policy,
                                            start,
                                        )
                                    },
                                )),
                            }
                        }
                    }
                    _ => Arc::new(flight.work.run(&git)),
                }
            };
            let answer = if checks.incomplete() {
                fetched = None;
                Arc::new(Answer::Superseded)
            } else {
                answer
            };
            let learned = git.learned.take();
            // A card's parts are kept as the job ends, whether or not a
            // request still waits for them.
            if let (Query::Card(query), Answer::Card(parts)) = (&flight.work.query, answer.as_ref())
            {
                self.lane.cards.keep(&flight.work.repo, query, parts);
            }
            if let (Query::CommitBlob(query), Answer::CommitBytes(bytes)) =
                (&flight.work.query, answer.as_ref())
            {
                self.lane.commit_bytes.keep(query, bytes.clone());
            }
            if let (Query::CommitFiles { oid, stamp }, Answer::CommitFiles(files)) =
                (&flight.work.query, answer.as_ref())
            {
                let owners: Vec<_> = flight
                    .waiters
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .filter_map(|(pane, _)| pane.upgrade())
                    .collect();
                for pane in owners.into_iter().filter(|pane| !pane.is_retired()) {
                    pane.commits
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .keep_files(&flight.work.repo, oid, stamp.clone(), files.clone());
                }
            }
            let mut state = self
                .lane
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(entry) = state.checkouts.get_mut(&self.root) else {
                return;
            };
            if let Some((stamp, checkout)) = learned {
                entry.facts = Some(CheckoutFacts {
                    repo: flight.work.repo.clone(),
                    stamp,
                    checkout,
                });
            }
            let mut index_inserted = false;
            let mut work_read = None;
            // A completed, stamp-checked index belongs to the checkout even
            // if a newer question withdrew the rank that requested it.
            if let Some((stamp, indexed)) = fetched {
                let finished = Instant::now();
                entry
                    .kept
                    .retain(|item| !matches!(item.query, Query::Index(_)));
                entry.kept.push_back(Kept {
                    repo: flight.work.repo.clone(),
                    query: Query::Index(stamp),
                    listing: flight.work.listing.clone(),
                    ready: Ready {
                        answer: indexed,
                        finished,
                        work_header: None,
                        count_only: false,
                    },
                });
                entry.index_used = Some(finished);
                index_inserted = true;
            }
            if !flight.wanted() {
                flight.abandon();
            } else {
                let finished = Instant::now();
                let ready = Ready {
                    answer,
                    finished,
                    work_header: flight.work_header().cloned(),
                    count_only: flight.work.query.count_only(),
                };
                entry.used = Some(finished);
                let catalog = flight.work.query.is_catalog();
                let keep = if catalog {
                    matches!(
                        (&flight.work.query, ready.answer.as_ref()),
                        (
                            _,
                            Answer::Indexed(_)
                                | Answer::History(_)
                                | Answer::Worktrees(_)
                                | Answer::Landed(_)
                                | Answer::CommitFiles(_)
                                | Answer::CommitFilePatch(_)
                        ) | (
                            Query::Together { .. }
                                | Query::Index(_)
                                | Query::Identify
                                | Query::Landed { .. },
                            Answer::GitFailed(_)
                        ) | (
                            Query::Index(_) | Query::Identify | Query::Landed { .. },
                            Answer::RepositoryRefused
                        )
                    ) || (flight.work.query.kept_bound().is_some()
                        && !matches!(ready.answer.as_ref(), Answer::Superseded))
                } else if matches!(flight.work.query, Query::WorkSearch(_)) {
                    false
                } else {
                    !matches!(ready.answer.as_ref(), Answer::Superseded)
                };
                if !catalog || keep {
                    entry.kept.retain(|item| {
                        item.query != flight.work.query
                            && !(flight.work.query.replaces_kind()
                                && item.query.same_kind(&flight.work.query))
                    });
                }
                if keep {
                    if let Query::Together { head, .. } = &flight.work.query {
                        entry.kept.retain(|item| !matches!(&item.query, Query::Together { head: old, .. } if old != head));
                    }
                    let bound = match flight.work.query {
                        Query::Together { .. } => Some(HISTORIES_PER_CHECKOUT),
                        ref query => query.kept_bound(),
                    };
                    if let Some(bound) = bound {
                        let mut same = entry
                            .kept
                            .iter()
                            .enumerate()
                            .filter(|(_, item)| item.query.same_kind(&flight.work.query));
                        if let Some((first, _)) = same.next() {
                            if same.count() + 1 >= bound {
                                entry.kept.remove(first);
                            }
                        }
                    }
                    let kept = Kept {
                        repo: flight.work.repo.clone(),
                        query: flight.work.query.clone(),
                        listing: flight.work.listing.clone(),
                        ready: ready.clone(),
                    };
                    if matches!(kept.query, Query::WorkList { .. }) {
                        let answer = kept.ready.answer.as_ref();
                        work_read = Some(WorkRead {
                            repo: kept.repo.clone(),
                            listing: kept.listing.clone(),
                            finished,
                            clean: matches!(answer, Answer::Listed(report) if report.total == 0),
                        });
                    }
                    if matches!(ready.answer.as_ref(), Answer::Listed(_)) {
                        entry.last_listed = Some(kept.clone());
                    }
                    if matches!(ready.answer.as_ref(), Answer::Indexed(_)) {
                        entry.index_used = Some(finished);
                        index_inserted = true;
                    }
                    if let Some(value) = ready
                        .work_header
                        .as_ref()
                        .filter(|_| !matches!(ready.answer.as_ref(), Answer::RepositoryRefused))
                    {
                        entry.work_header = Some(KeptWorkHeader {
                            repo: kept.repo.clone(),
                            listing: kept.listing.clone(),
                            value: value.clone(),
                        });
                    }
                    entry.kept.push_back(kept);
                }
                flight.finish(ready);
            }
            entry.running = entry.waiting.pop_front();
            let idle = entry.running.is_none();
            if index_inserted {
                trim_indexes(&mut state);
            }
            if let Some(read) = work_read {
                state.remember_work_read(&self.root, read);
            }
            if idle {
                state.running -= 1;
                self.armed = false;
                drop(state);
                self.lane.start_queued();
                return;
            }
        }
    }
}

fn work_search_job_limit() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("HERDR_TEST_WORK_SEARCH_JOB_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        return Duration::from_millis(ms).min(JOB_LIMIT);
    }
    JOB_LIMIT
}

fn trim_indexes(state: &mut State) {
    let mut indexed: Vec<_> = state
        .checkouts
        .iter_mut()
        .filter_map(|(_, entry)| {
            let paths = entry
                .kept
                .iter()
                .find_map(|kept| match kept.ready.answer.as_ref() {
                    Answer::Indexed(index) => Some(index.path_count()),
                    _ => None,
                })?;
            Some((entry, paths))
        })
        .collect();
    let mut paths: usize = indexed.iter().map(|(_, paths)| *paths).sum();
    let mut lists = indexed.len();
    if paths > INDEX_PATHS || lists > INDEX_CHECKOUTS {
        indexed.sort_unstable_by_key(|(entry, _)| entry.index_used);
        for (entry, size) in indexed {
            if paths <= INDEX_PATHS && lists <= INDEX_CHECKOUTS {
                break;
            }
            entry
                .kept
                .retain(|kept| !matches!(kept.query, Query::Index(_)));
            entry.index_used = None;
            paths -= size;
            lists -= 1;
        }
    }
}

impl Drop for CheckoutSlot {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = self
            .lane
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = state.checkouts.get_mut(&self.root) {
            for flight in entry
                .running
                .take()
                .into_iter()
                .chain(entry.waiting.drain(..))
            {
                flight.abandon();
            }
        }
        state.running -= 1;
    }
}

#[derive(Clone, Copy)]
pub(super) enum Command {
    Layout,
    NamedLayout,
    NamedObjects,
    CommitFiles,
    CommitBlob,
    CommitFilePatch {
        hunks: bool,
    },
    Status,
    Refs,
    OriginHead,
    Default,
    Excludes,
    MergeBase,
    ObjectFormat,
    Raw {
        counts: bool,
    },
    CachedRaw,
    Patch,
    CheckedPatch,
    Hunks,
    ContentIds,
    Index,
    History,
    Worktrees,
    Tips,
    Landed,
    Message,
    IsAncestor,
    OriginUrl,
    IssueTracker,
    Blame,
    BlamePath,
    FileLog,
    Unlanded,
    CommitPatch,
    /// The same without following the path: a commit that added the file
    /// shows it added, never copied from another file.
    CommitPatchAlone,
    Grep,
}

impl Command {
    fn reads_worktree_changes(self) -> bool {
        matches!(
            self,
            Self::Status
                | Self::Raw { .. }
                | Self::CachedRaw
                | Self::Patch
                | Self::CheckedPatch
                | Self::Hunks
                | Self::ContentIds
        )
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Layout => &[
                "rev-parse",
                "--path-format=absolute",
                "--git-common-dir",
                "--git-path",
                "objects",
            ],
            Self::NamedLayout => &[
                "rev-parse",
                "--path-format=absolute",
                "--git-common-dir",
                "--git-path",
                "objects",
                "--show-object-format",
            ],
            Self::NamedObjects => &["cat-file", "--batch-command"],
            Self::CommitBlob => &["cat-file", "--batch-command"],
            Self::CommitFiles => &[
                "diff-tree",
                "--root",
                "--diff-merges=first-parent",
                "--format=%P",
                "--raw",
                "--numstat",
                "-z",
                "--abbrev=64",
                "-M",
                "-r",
                "--no-show-signature",
                "--no-notes",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--ignore-submodules=none",
            ],
            Self::CommitFilePatch { hunks: false } => &[
                "show",
                "--format=",
                "--root",
                "--diff-merges=first-parent",
                "--patch",
                "-U3",
                "-M",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--ignore-submodules=none",
                "--submodule=short",
                "--no-show-signature",
                "--no-notes",
            ],
            Self::CommitFilePatch { hunks: true } => &[
                "show",
                "--format=",
                "--root",
                "--diff-merges=first-parent",
                "--patch",
                "-U0",
                "-M",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--ignore-submodules=none",
                "--submodule=short",
                "--no-show-signature",
                "--no-notes",
            ],
            Self::Status => &[
                "status",
                "--porcelain=v2",
                "--branch",
                "-z",
                "--untracked-files=all",
                "--ignore-submodules=none",
                "--renames",
            ],
            Self::Refs => &[
                "for-each-ref",
                "--format=%(refname)%00%(objectname)%00%(symref)",
                "refs/heads",
            ],
            Self::OriginHead => &[
                "symbolic-ref",
                "--quiet",
                "--no-recurse",
                "refs/remotes/origin/HEAD",
            ],
            Self::Default => &[
                "config",
                "--local",
                "--no-includes",
                "--get",
                "land.default",
            ],
            Self::Excludes => &[
                "config",
                "--includes",
                "--null",
                "--path",
                "--get",
                "core.excludesFile",
            ],
            Self::MergeBase => &["merge-base"],
            Self::ObjectFormat => &["rev-parse", "--show-object-format"],
            Self::Raw { counts: false } => &[
                "diff",
                "--raw",
                "--abbrev=64",
                "-z",
                "--find-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=none",
            ],
            Self::Raw { counts: true } => &[
                "diff",
                "--raw",
                "--abbrev=64",
                "--numstat",
                "-z",
                "--find-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=none",
            ],
            Self::CachedRaw => &[
                "diff",
                "--cached",
                "--raw",
                "--abbrev=64",
                "-z",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=none",
            ],
            Self::Patch | Self::CheckedPatch => &[
                "diff",
                "--patch",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--find-renames",
                "--ignore-submodules=none",
                "--submodule=short",
                "-U3",
            ],
            Self::Hunks => &[
                "diff",
                "--patch",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--full-index",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--find-renames",
                "--ignore-submodules=none",
                "--submodule=short",
                "--line-prefix=",
                "--output-indicator-old=-",
                "--output-indicator-new=+",
                "--inter-hunk-context=0",
                "-U0",
            ],
            Self::ContentIds => &[
                "diff",
                "--raw",
                "--abbrev=64",
                "-z",
                "--patch",
                "--full-index",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--ignore-submodules=none",
                "--submodule=short",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--line-prefix=",
                "--output-indicator-old=-",
                "--output-indicator-new=+",
                "--inter-hunk-context=0",
                "--unified=0",
            ],
            Self::Index => &["ls-files", "--cached", "--deduplicate", "-z"],
            Self::Worktrees => &["worktree", "list", "--porcelain", "-z"],
            // The format, built from object ids, and the ref patterns follow.
            Self::Tips => &["for-each-ref"],
            Self::Landed => &[
                "log",
                "--first-parent",
                "--no-show-signature",
                "--no-notes",
                "--no-color",
                // Raw bytes: what is not UTF-8 is replaced, never re-encoded.
                "--encoding=none",
                "-z",
                "--format=%H%x1f%h%x1f%ct%x1f%s",
                "-n",
                "31",
            ],
            Self::Message => &["cat-file", "commit"],
            Self::IsAncestor => &["merge-base", "--is-ancestor"],
            Self::OriginUrl => &[
                "config",
                "--local",
                "--no-includes",
                "--null",
                "--get-all",
                "remote.origin.url",
            ],
            Self::IssueTracker => &[
                "config",
                "--local",
                "--no-includes",
                "--null",
                "--get-all",
                "herdr.issueTracker",
            ],
            // The line range, `--` and the path follow.
            Self::Blame => &[
                "blame",
                "--porcelain",
                "--no-progress",
                "--root",
                "--no-textconv",
                "--encoding=none",
            ],
            // The path follows: git prints what HEAD holds there, if anything.
            Self::BlamePath => &["ls-tree", "-z", "--full-tree", "HEAD", "--"],
            // `-n`, the start, `--` and the path follow.
            // The root commit shows its files created whatever
            // `log.showRoot` says.
            Self::FileLog => &[
                "log",
                "--root",
                "--follow",
                "--find-renames",
                "--name-status",
                "--no-ext-diff",
                "--no-textconv",
                "--no-show-signature",
                "--no-notes",
                "--no-color",
                "--encoding=none",
                "-z",
                "--format=%x1e%H%x1f%h%x1f%ct%x1f%s",
            ],
            // `-n`, the range, `--` and each name the file had follow.
            // Unsimplified: a merge's side whose version was not kept is
            // still a commit the default branch does not hold.
            Self::Unlanded => &[
                "log",
                "--full-history",
                "--no-show-signature",
                "--no-notes",
                "--no-color",
                "--format=%H",
            ],
            // The commit, `--` and the path follow. The root commit shows
            // its files created, and every header names `a/` and `b/`,
            // whatever the repository's or the user's settings say.
            Self::CommitPatch => &[
                "show",
                "--format=",
                "--root",
                "--raw",
                "--abbrev=64",
                "-z",
                "--patch",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--follow",
                "--find-renames",
                "--diff-merges=first-parent",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--ignore-submodules=none",
                "--submodule=short",
                "--no-show-signature",
                "--no-notes",
                "-U3",
            ],
            Self::CommitPatchAlone => &[
                "show",
                "--format=",
                "--root",
                "--raw",
                "--abbrev=64",
                "-z",
                "--patch",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--no-renames",
                "--diff-merges=first-parent",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--ignore-submodules=none",
                "--submodule=short",
                "--no-show-signature",
                "--no-notes",
                "-U3",
            ],
            // `--`, the name as fixed text, `--` and what is left out follow.
            Self::Grep => &[
                "grep",
                "--no-color",
                "--no-textconv",
                "--no-recurse-submodules",
                "--full-name",
                "--line-number",
                "--column",
                "--null",
                "-I",
                "-F",
                "-w",
            ],
            Self::History => &[
                "log",
                "--no-merges",
                "--full-history",
                "--full-diff",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--diff-merges=first-parent",
                "--no-show-signature",
                "--no-notes",
                "--no-color",
                "--name-only",
                "-z",
                "--format=%x00%P",
                "-n",
                "200",
            ],
        }
    }
}

pub(super) struct Git<'a> {
    flight: &'a Flight,
    commit_bytes: &'a super::commit_files::BytesCache,
    deadline: Instant,
    layout_checked: Cell<bool>,
    list: Option<Ready>,
    known: Option<ChangeCheckout>,
    learned: RefCell<Option<(CheckoutFactsStamp, ChangeCheckout)>>,
}

impl Git<'_> {
    pub(super) fn reclaimed_confirmation(&self) -> bool {
        self.flight.reclaimed_confirmation
    }
    pub(super) fn commit_bytes(&self) -> &super::commit_files::BytesCache {
        self.commit_bytes
    }
    /// Read abbreviation candidates alongside the layout probe. Commit
    /// contents are read only after the reported layout agrees with the
    /// worktree and object directory the lane already checked on disk.
    pub(super) fn named_layout(&self, args: &[&OsStr]) -> io::Result<Vec<u8>> {
        let layout = self
            .run_pinned(Command::NamedLayout, args, None, |_, stdout| {
                read_metadata(stdout).map(|bytes| (bytes, false))
            })?
            .ok_or(io::ErrorKind::InvalidData)?;
        let end = layout
            .iter()
            .enumerate()
            .filter(|(_, byte)| **byte == b'\n')
            .nth(1)
            .map(|(index, _)| index + 1)
            .ok_or(io::ErrorKind::InvalidData)?;
        let policy = self
            .flight
            .work
            .listing
            .policy
            .get()
            .ok_or(io::ErrorKind::PermissionDenied)?;
        self.flight
            .work
            .repo
            .check_git_layout(&policy.policy, &layout[..end])?;
        self.layout_checked.set(true);
        Ok(layout[end..].to_vec())
    }

    pub(super) fn batch<T: Send>(
        &self,
        operation: Command,
        read: impl FnOnce(ChildStdin, ChildStdout) -> io::Result<(T, bool)> + Send,
    ) -> io::Result<Option<T>> {
        self.ensure_layout()?;
        self.run_pinned(operation, &[], None, |stdin, stdout| {
            read(stdin.ok_or(io::ErrorKind::BrokenPipe)?, stdout)
        })
    }

    pub(super) fn full_list(&self) -> Option<&super::checkout::Report> {
        match self.list.as_ref()?.answer.as_ref() {
            Answer::Listed(report) => Some(report),
            _ => None,
        }
    }

    pub(super) fn publish_checkout(&self, checkout: ChangeCheckout) {
        let _ = self.flight.checkout.set(checkout);
    }

    pub(super) fn publish_work_header(&self, facts: (WorkCheckout, Option<u64>)) {
        self.publish_checkout(facts.0.checkout.clone());
        let _ = self.flight.work_header.set(facts);
    }

    /// The checkout's facts held by the lane when this job started, still
    /// valid by the inputs they were read from.
    pub(super) fn known_checkout(&self) -> Option<ChangeCheckout> {
        self.known.clone()
    }

    pub(super) fn learn(&self, stamp: CheckoutFactsStamp, checkout: ChangeCheckout) {
        *self.learned.borrow_mut() = Some((stamp, checkout));
    }

    pub(super) fn check(&self) -> io::Result<()> {
        if Instant::now() >= self.deadline || !self.flight.wanted() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }

    pub(super) fn output(
        &self,
        root: &Path,
        operation: Command,
        args: &[&OsStr],
        excludes: Option<&OsStr>,
    ) -> io::Result<Option<Vec<u8>>> {
        self.run(root, operation, args, excludes, read_metadata)
    }

    pub(super) fn run<T: Send>(
        &self,
        root: &Path,
        operation: Command,
        args: &[&OsStr],
        excludes: Option<&OsStr>,
        read: impl FnOnce(ChildStdout) -> io::Result<T> + Send,
    ) -> io::Result<Option<T>> {
        self.run_until(root, operation, args, excludes, |stdout| {
            read(stdout).map(|output| (output, false))
        })
    }

    /// Runs `operation` while `read` takes its output. When `read` says it
    /// stopped early, git is stopped and reaped at once and what was read is
    /// the answer, whatever git's exit.
    pub(super) fn run_until<T: Send>(
        &self,
        root: &Path,
        operation: Command,
        args: &[&OsStr],
        excludes: Option<&OsStr>,
        read: impl FnOnce(ChildStdout) -> io::Result<(T, bool)> + Send,
    ) -> io::Result<Option<T>> {
        let repo = &self.flight.work.repo;
        if root != repo.root {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.ensure_layout()?;
        self.run_pinned(operation, args, excludes, |_, stdout| read(stdout))
            .map_err(|error| {
                let failure = error
                    .get_ref()
                    .and_then(|cause| cause.downcast_ref::<GitFailure>());
                match (operation, failure) {
                    // Existing callers still read the legacy outer kind.
                    (Command::Blame, Some(failure)) => {
                        io::Error::new(io::ErrorKind::NotFound, *failure)
                    }
                    (Command::CommitPatch | Command::CommitPatchAlone, Some(failure)) => {
                        io::Error::new(io::ErrorKind::InvalidData, *failure)
                    }
                    _ => error,
                }
            })
    }

    fn ensure_layout(&self) -> io::Result<()> {
        if !self.layout_checked.get() {
            let repo = &self.flight.work.repo;
            let policy = self
                .flight
                .work
                .listing
                .policy
                .get()
                .ok_or(io::ErrorKind::PermissionDenied)?;
            let layout = self
                .run_pinned(Command::Layout, &[], None, |_, stdout| {
                    read_metadata(stdout).map(|output| (output, false))
                })?
                .ok_or(io::ErrorKind::InvalidData)?;
            repo.check_git_layout(&policy.policy, &layout)?;
            self.layout_checked.set(true);
        }
        Ok(())
    }

    fn run_pinned<T: Send>(
        &self,
        operation: Command,
        args: &[&OsStr],
        excludes: Option<&OsStr>,
        read: impl FnOnce(Option<ChildStdin>, ChildStdout) -> io::Result<(T, bool)> + Send,
    ) -> io::Result<Option<T>> {
        let policy = self
            .flight
            .work
            .listing
            .policy
            .get()
            .ok_or(io::ErrorKind::PermissionDenied)?;
        PinnedGit {
            repo: &self.flight.work.repo,
            policy: &policy.policy,
            check: &|| self.check(),
        }
        .run(operation, args, excludes, read)
    }
}

pub(super) fn issue_tracker(repo: &Repository, policy: &Policy) -> io::Result<Option<String>> {
    use super::commits::{configured_issue_repository, issue_repository};

    let deadline = Instant::now() + JOB_LIMIT;
    let git = PinnedGit {
        repo,
        policy,
        check: &|| {
            if Instant::now() < deadline {
                Ok(())
            } else {
                Err(io::ErrorKind::TimedOut.into())
            }
        },
    };
    let tracker = match git.issue_config(Command::IssueTracker, configured_issue_repository)? {
        Some(tracker) => Some(tracker),
        None => git.issue_config(Command::OriginUrl, issue_repository)?,
    };
    Ok(tracker.map(|repo| repo.base()))
}

struct PinnedGit<'a> {
    repo: &'a Repository,
    policy: &'a Policy,
    check: &'a dyn Fn() -> io::Result<()>,
}

/// The Git error kind carried inside the legacy I/O error for history callers.
#[derive(Clone, Copy, Debug)]
pub(super) struct GitFailure {
    kind: io::ErrorKind,
}

impl GitFailure {
    pub(super) fn is_missing(error: &io::Error) -> bool {
        error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<Self>())
            .is_some_and(|failure| failure.kind == io::ErrorKind::NotFound)
    }
}

impl std::fmt::Display for GitFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "git command failed: {}", self.kind)
    }
}

impl std::error::Error for GitFailure {}

impl PinnedGit<'_> {
    fn issue_config(
        &self,
        operation: Command,
        parse: fn(&str) -> Option<super::commits::IssueRepository>,
    ) -> io::Result<Option<super::commits::IssueRepository>> {
        use super::commits::ORIGIN_URL_BYTES;

        self.run(operation, &[], None, |_, stdout| {
            // Read one extra byte to distinguish a complete value from a prefix.
            let mut output = Vec::new();
            let mut stdout = stdout.take((ORIGIN_URL_BYTES + 2) as u64);
            let first_only = matches!(operation, Command::OriginUrl);
            if first_only {
                BufReader::new(stdout).read_until(0, &mut output)?;
            } else {
                stdout.read_to_end(&mut output)?;
            }
            if output.len() > ORIGIN_URL_BYTES + 1 {
                return Ok((None, true));
            }
            let value = output.strip_suffix(b"\0");
            let repository = value.and_then(|value| {
                // NUL framing distinguishes duplicate values from whitespace in one value.
                if value.contains(&0) {
                    return None;
                }
                parse(std::str::from_utf8(value).ok()?)
            });
            Ok((repository, first_only && value.is_some()))
        })
        .map(Option::flatten)
    }

    fn run<T: Send>(
        &self,
        operation: Command,
        args: &[&OsStr],
        excludes: Option<&OsStr>,
        read: impl FnOnce(Option<ChildStdin>, ChildStdout) -> io::Result<(T, bool)> + Send,
    ) -> io::Result<Option<T>> {
        let result = self.run_command(operation, args, excludes, read);
        if !result.as_ref().is_err_and(GitFailure::is_missing) {
            return result;
        }
        // Git exits the same way for all it cannot do, so ask it whether it
        // holds what the command names.
        let missing = if matches!(operation, Command::Blame) {
            let path = args.last().ok_or(io::ErrorKind::InvalidInput)?;
            let held = self.run_command(Command::BlamePath, &[path], None, |_, stdout| {
                read_metadata(stdout).map(|output| (output, false))
            });
            matches!(held, Ok(Some(entry)) if !is_file_entry(&entry))
        } else {
            self.commit_missing(args)
        };
        let kind = if missing {
            io::ErrorKind::NotFound
        } else {
            io::ErrorKind::InvalidData
        };
        Err(io::Error::new(kind, GitFailure { kind }))
    }

    /// Whether git says it does not hold the commit `args` name: the first
    /// object id, which options can precede and `--` ends.
    fn commit_missing(&self, args: &[&OsStr]) -> bool {
        use std::io::Write as _;

        let Some(oid) = args
            .iter()
            .take_while(|arg| arg.as_encoded_bytes() != b"--")
            .find_map(|arg| super::checkout::oid(arg.as_encoded_bytes()).ok())
        else {
            return false;
        };
        self.run_command(Command::NamedObjects, &[], None, |input, output| {
            let mut input = input.ok_or(io::ErrorKind::BrokenPipe)?;
            writeln!(input, "info {oid}")?;
            drop(input);
            let missing = read_metadata(output)? == format!("{oid} missing\n").as_bytes();
            Ok((missing, false))
        })
        .is_ok_and(|missing| missing == Some(true))
    }

    fn run_command<T: Send>(
        &self,
        operation: Command,
        args: &[&OsStr],
        excludes: Option<&OsStr>,
        read: impl FnOnce(Option<ChildStdin>, ChildStdout) -> io::Result<(T, bool)> + Send,
    ) -> io::Result<Option<T>> {
        (self.check)()?;
        let repo = self.repo;
        repo.recheck(self.policy)?;
        let mut command = git_command();
        // A search leaves files out by pathspec magic.
        command.arg(if matches!(operation, Command::Grep) {
            "--noglob-pathspecs"
        } else {
            "--literal-pathspecs"
        });
        if let Some(config) = &repo.external {
            config.pin(&mut command);
        } else if operation.reads_worktree_changes() || matches!(operation, Command::Blame) {
            let filters =
                config::local_filters(&repo.root, &repo.git_dir, &repo.common_dir, self.check)?;
            config::pin_filters(&mut command, &filters);
            if operation.reads_worktree_changes() {
                use_user_config(&mut command);
            }
        }
        if matches!(
            operation,
            Command::Patch
                | Command::CheckedPatch
                | Command::Hunks
                | Command::ContentIds
                | Command::CommitPatch
                | Command::CommitPatchAlone
                | Command::CommitFilePatch { .. }
        ) {
            command.args(["-c", "core.quotePath=true"]);
        }
        if matches!(
            operation,
            Command::Patch | Command::CheckedPatch | Command::Hunks
        ) {
            command
                .args(["-c", "diff.interHunkContext=0", "-c"])
                .arg(format!("diff.orderFile={}", null_device()));
        }
        if let Some(excludes) = excludes {
            let mut setting = OsString::from("core.excludesFile=");
            setting.push(excludes);
            command.arg("-c").arg(setting);
        }
        let mut git_dir = OsString::from("--git-dir=");
        git_dir.push(&repo.git_dir);
        let mut work_tree = OsString::from("--work-tree=");
        work_tree.push(&repo.root);
        command
            .arg("-C")
            .arg(&repo.root)
            .arg(git_dir)
            .arg(work_tree)
            .args(operation.args().iter().map(|&arg| {
                if repo.external.is_some() && arg == "--ignore-submodules=none" {
                    "--ignore-submodules=dirty"
                } else {
                    arg
                }
            }));
        if matches!(operation, Command::CheckedPatch) {
            command.arg("--full-index");
        }
        command
            .args(args)
            .stdin(
                if matches!(operation, Command::NamedObjects | Command::CommitBlob) {
                    Stdio::piped()
                } else {
                    Stdio::null()
                },
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if matches!(
            operation,
            Command::CommitFiles
                | Command::CommitFilePatch { .. }
                | Command::CommitPatch
                | Command::CommitPatchAlone
        ) {
            // Git before 2.41 ignores GIT_ATTR_SOURCE and uses working-tree attributes.
            // These commands pass the commit just before the path separator.
            if let Some(commit) = args.iter().copied().take_while(|arg| *arg != "--").last() {
                command.env("GIT_ATTR_SOURCE", commit);
            }
        }
        if !matches!(operation, Command::Layout | Command::NamedLayout) {
            // Data commands use the paths the layout probe verified.
            command
                .env("GIT_COMMON_DIR", &repo.common_dir)
                .env("GIT_OBJECT_DIRECTORY", &repo.objects);
        }
        if matches!(operation, Command::Excludes) {
            inherit_config_env(&mut command, "GIT_CONFIG_GLOBAL");
        }
        run_child(command, operation, self.check, read)
    }
}

fn use_user_config(command: &mut std::process::Command) {
    for name in [
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "GIT_CONFIG_NOSYSTEM",
    ] {
        inherit_config_env(command, name);
    }
}

fn inherit_config_env(command: &mut std::process::Command, name: &str) {
    if let Some(value) = std::env::var_os(name) {
        command.env(name, value);
    } else {
        command.env_remove(name);
    }
}

fn null_device() -> &'static str {
    if cfg!(windows) {
        "NUL"
    } else {
        "/dev/null"
    }
}

fn git_command() -> std::process::Command {
    let mut command = crate::noninteractive_process::command("git");
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            command.env_remove(key);
        }
    }
    let null = null_device();
    command
        .args([
            "--no-optional-locks",
            "--no-pager",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "-c",
            "diff.autoRefreshIndex=false",
            "-c",
        ])
        .arg(format!("core.hooksPath={null}"));
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_GLOBAL", null);
    command
}

fn run_child<T: Send>(
    mut command: std::process::Command,
    operation: Command,
    check: &dyn Fn() -> io::Result<()>,
    read: impl FnOnce(Option<ChildStdin>, ChildStdout) -> io::Result<(T, bool)> + Send,
) -> io::Result<Option<T>> {
    crate::platform::git_job::configure(&mut command);
    let process = GitChild {
        child: command.spawn()?,
        reaped: false,
    };
    std::thread::scope(|scope| {
        // Drop the guard in the scope body, before scope waits for the pipe reader.
        let mut process = process;
        let stdout = process
            .child
            .stdout
            .take()
            .ok_or(io::ErrorKind::BrokenPipe)?;
        let stdin = process.child.stdin.take();
        let reader = std::thread::Builder::new()
            .name("herdr-git-output".into())
            .spawn_scoped(scope, move || read(stdin, stdout))?;
        let mut reader = Some(reader);
        let mut joined = None;
        let status = loop {
            check()?;
            // A descendant holding stdout open must remain in the killable group.
            if reader.as_ref().is_none_or(|reader| reader.is_finished()) {
                if let Some(reader) = reader.take() {
                    joined = Some(reader.join().map_err(|_| io::ErrorKind::Other)??);
                }
                if matches!(joined, Some((_, true))) {
                    // Stopped early: dropping the process kills and reaps it.
                    drop(process);
                    let (output, _) = joined.ok_or(io::ErrorKind::Other)?;
                    return Ok(Some(output));
                }
                if let Some(status) = process.child.try_wait()? {
                    process.reaped = true;
                    break status;
                }
            }
            std::thread::sleep(POLL);
        };
        let (output, _) = joined.ok_or(io::ErrorKind::Other)?;
        if status.success() {
            return Ok(Some(output));
        }
        if status.code() == Some(128) {
            match operation {
                Command::Blame
                | Command::CommitPatch
                | Command::CommitPatchAlone
                | Command::Message
                | Command::IsAncestor
                | Command::CommitFiles
                | Command::CommitFilePatch { .. } => {
                    let kind = io::ErrorKind::NotFound;
                    return Err(io::Error::new(kind, GitFailure { kind }));
                }
                _ => {}
            }
        }
        if status.code() == Some(1)
            && matches!(
                operation,
                Command::OriginHead
                    | Command::Default
                    | Command::Excludes
                    | Command::MergeBase
                    | Command::IsAncestor
                    | Command::OriginUrl
                    | Command::IssueTracker
                    | Command::Grep
            )
        {
            return Ok(None);
        }
        Err(io::ErrorKind::InvalidData.into())
    })
}

/// Whether a tree entry, `<mode> <type> <id>\t<path>`, is a file's.
fn is_file_entry(entry: &[u8]) -> bool {
    entry.split(|&byte| byte == b' ').nth(1) == Some(b"blob")
}

fn read_metadata(stdout: ChildStdout) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    stdout.take(METADATA_LIMIT + 1).read_to_end(&mut output)?;
    if output.len() as u64 > METADATA_LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(output)
}

struct GitChild {
    child: Child,
    reaped: bool,
}

impl Drop for GitChild {
    fn drop(&mut self) {
        if !self.reaped {
            crate::platform::git_job::kill(&mut self.child);
            let _ = self.child.wait();
        }
    }
}

pub(super) fn path_from_git(bytes: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt as _;
        Path::new(OsStr::from_bytes(bytes))
    };
    #[cfg(not(unix))]
    let path = Path::new(std::str::from_utf8(bytes).ok()?);
    if bytes.is_empty()
        || path
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return None;
    }
    Some(path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Windows has no ownership check yet, so every checkout is refused there.
    #[cfg(unix)]
    struct TestRepository(PathBuf);

    #[cfg(unix)]
    impl TestRepository {
        fn new() -> Self {
            let mut nonce = [0; 8];
            getrandom::fill(&mut nonce).unwrap();
            let path =
                std::env::temp_dir().join(format!("git-lane-{:016x}", u64::from_ne_bytes(nonce)));
            std::fs::create_dir(&path).unwrap();
            let repo = Self(path);
            repo.git(&["init", "-q", "-b", "main"]);
            repo.git(&["config", "--local", "user.name", "Test"]);
            repo.git(&["config", "--local", "user.email", "test@example.invalid"]);
            std::fs::write(repo.0.join("first.txt"), "first\n").unwrap();
            repo.git(&["add", "first.txt"]);
            repo.git(&["commit", "-qm", "first"]);
            repo
        }

        fn git(&self, args: &[&str]) -> String {
            let mut git = std::process::Command::new("git");
            for (key, _) in std::env::vars_os() {
                if key.as_encoded_bytes().starts_with(b"GIT_") {
                    git.env_remove(key);
                }
            }
            let output = git
                .args(["-c", "core.editor=true", "-C"])
                .arg(&self.0)
                .args(args)
                .env("GIT_EDITOR", "true")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap()
        }

        fn prepare_filter(&self) {
            std::fs::write(self.0.join(".gitattributes"), "first.txt filter=demo\n").unwrap();
            self.git(&["add", ".gitattributes"]);
            self.git(&["commit", "-qm", "add attributes"]);
            // A different size ensures Git reads the file even on a coarse clock.
            std::fs::write(self.0.join("first.txt"), "modified content\n").unwrap();
        }

        fn count(root: &Path, external: bool) -> usize {
            let root = root.canonicalize().unwrap();
            let roots = (!external).then(|| root.clone());
            let mut policy = Policy::new(None, roots, &[], &[], []);
            if external {
                policy = policy.with_roots(std::slice::from_ref(&root));
            }
            let repo = Repository::at(&root, &policy).unwrap();
            assert_eq!(repo.external.is_some(), external);
            let listing = Arc::new(Listing::default());
            listing.policy.publish(policy);
            let pane = Arc::new(PaneFiles::default());
            let flight = Lane::default()
                .queue_work(Work {
                    repo,
                    query: Query::WorkList { count_only: true },
                    listing,
                    checkout_id: "1".into(),
                    owner: Arc::downgrade(&pane),
                    access: Arc::default(),
                })
                .unwrap();
            let ready = flight.wait(Duration::from_secs(5)).expect("change count");
            let Answer::Listed(report) = ready.answer.as_ref() else {
                panic!("expected a change report");
            };
            report.total
        }

        fn run_with(
            &self,
            command: Command,
            args: &[&OsStr],
            external: bool,
        ) -> io::Result<Option<Vec<u8>>> {
            let root = self.0.canonicalize().unwrap();
            let roots = (!external).then(|| root.clone());
            let mut policy = Policy::new(None, roots, &[], &[], []);
            if external {
                policy = policy.with_roots(std::slice::from_ref(&root));
            }
            let repo = Repository::at(&root, &policy).unwrap();
            assert_eq!(repo.external.is_some(), external);
            PinnedGit {
                repo: &repo,
                policy: &policy,
                check: &|| Ok(()),
            }
            .run(command, args, None, |_, stdout| {
                read_metadata(stdout).map(|out| (out, false))
            })
        }

        fn run(&self, command: Command, args: &[&OsStr]) -> io::Result<Option<Vec<u8>>> {
            self.run_with(command, args, true)
        }
    }

    #[cfg(unix)]
    impl Drop for TestRepository {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn check_repository_filters_are_skipped(external: bool) {
        let repo = TestRepository::new();
        repo.prepare_filter();
        assert_eq!(TestRepository::count(&repo.0, external), 1);
        repo.git(&[
            "config",
            "--local",
            "filter.demo.clean",
            "touch .git/clean-ran; cat",
        ]);
        repo.git(&[
            "config",
            "--local",
            "filter.demo.process",
            "touch .git/process-ran",
        ]);
        for (key, marker) in [("process", "process-ran"), ("clean", "clean-ran")] {
            let marker = repo.0.join(".git").join(marker);
            repo.git(&["status", "--porcelain"]);
            std::fs::remove_file(&marker).expect("ordinary Git ran the filter");
            let count = TestRepository::count(&repo.0, external);
            assert!(!marker.exists(), "change counting ran the {key} filter");
            assert_eq!(count, 1);
            repo.git(&[
                "config",
                "--local",
                "--unset",
                &format!("filter.demo.{key}"),
            ]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn internal_blame_skips_repository_filters() {
        let repo = TestRepository::new();
        repo.prepare_filter();
        let args = [
            OsStr::new("-L"),
            OsStr::new("1,1"),
            OsStr::new("--"),
            OsStr::new("first.txt"),
        ];
        for (key, marker) in [("process", "process-ran"), ("clean", "clean-ran")] {
            repo.git(&[
                "config",
                "--local",
                &format!("filter.demo.{key}"),
                &format!(
                    "touch .git/{marker}{}",
                    if key == "clean" { "; cat" } else { "" }
                ),
            ]);
            let marker_path = repo.0.join(".git").join(marker);
            repo.git(&["blame", "--porcelain", "-L", "1,1", "--", "first.txt"]);
            std::fs::remove_file(&marker_path).expect("ordinary Git blame ran the filter");
            let output = repo.run_with(Command::Blame, &args, false).unwrap();
            assert!(output.is_some());
            assert!(
                !marker_path.exists(),
                "internal blame ran the {key} filter"
            );
            repo.git(&[
                "config",
                "--local",
                "--unset",
                &format!("filter.demo.{key}"),
            ]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn internal_diff_commands_pin_format_against_user_config() {
        const FIXTURE: &str = "HERDR_TEST_DIFF_FORMAT_PIN_FIXTURE";
        if let Some(root) = std::env::var_os(FIXTURE) {
            let repo = std::mem::ManuallyDrop::new(TestRepository(PathBuf::from(root)));
            let patch_args = [OsStr::new("HEAD"), OsStr::new("--"), OsStr::new("café.txt")];
            let hunk_args = [OsStr::new("HEAD"), OsStr::new("--"), OsStr::new("gap.txt")];
            let count_hunks = |bytes: &[u8]| {
                bytes
                    .split(|&byte| byte == b'\n')
                    .filter(|line| line.starts_with(b"@@ "))
                    .count()
            };
            for (label, operation) in [("Patch", Command::Patch), ("CheckedPatch", Command::CheckedPatch)] {
                let output = repo.run_with(operation, &patch_args, false).unwrap().unwrap();
                assert!(
                    output
                        .windows(br"\303\251".len())
                        .any(|window| window == br"\303\251"),
                    "{label} did not quote path: {}",
                    String::from_utf8_lossy(&output)
                );
                assert!(
                    !output
                        .windows("café.txt".len())
                        .any(|window| window == "café.txt".as_bytes()),
                    "{label} leaked unquoted path"
                );
                assert_eq!(count_hunks(&output), 2, "{label} merged hunks");
            }
            let hunks = repo.run_with(Command::Hunks, &hunk_args, false).unwrap().unwrap();
            assert_eq!(count_hunks(&hunks), 2, "Hunks merged hunks");
            let quoted_hunks = repo
                .run_with(Command::Hunks, &patch_args, false)
                .unwrap()
                .unwrap();
            assert!(
                quoted_hunks
                    .windows(br"\303\251".len())
                    .any(|window| window == br"\303\251"),
                "Hunks did not quote path"
            );
            return;
        }

        let repo = TestRepository::new();
        let initial: String = (1..=12).map(|n| format!("line {n}\n")).collect();
        std::fs::write(repo.0.join("café.txt"), &initial).unwrap();
        std::fs::write(repo.0.join("gap.txt"), &initial).unwrap();
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-qm", "add format fixtures"]);
        let edited_patch = initial
            .replace("line 1\n", "changed 1\n")
            .replace("line 10\n", "changed 10\n");
        let edited_gap = initial
            .replace("line 1\n", "changed 1\n")
            .replace("line 5\n", "changed 5\n");
        std::fs::write(repo.0.join("café.txt"), edited_patch).unwrap();
        std::fs::write(repo.0.join("gap.txt"), edited_gap).unwrap();

        let config = repo.0.join(".git/global.cfg");
        std::fs::write(
            &config,
            "[core]\n    quotePath = false\n\
             [diff]\n    interHunkContext = 5\n    orderFile = absent-order-file\n",
        )
        .unwrap();
        // Prove ordinary Git picks up the global overrides.
        let ordinary = std::process::Command::new("git")
            .args(["-C"])
            .arg(&repo.0)
            .args(["diff", "--patch", "-U3", "HEAD", "--", "café.txt"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &config)
            .output()
            .unwrap();
        assert!(
            !ordinary.status.success(),
            "expected global diff.orderFile to fail ordinary git diff"
        );
        let ordinary_fmt = std::process::Command::new("git")
            .args(["-C"])
            .arg(&repo.0)
            .args([
                "-c",
                &format!("diff.orderFile={}", null_device()),
                "diff",
                "--patch",
                "-U3",
                "HEAD",
                "--",
                "café.txt",
            ])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &config)
            .output()
            .unwrap();
        assert!(ordinary_fmt.status.success());
        assert!(
            ordinary_fmt
                .stdout
                .windows("café.txt".len())
                .any(|window| window == "café.txt".as_bytes()),
            "expected global core.quotePath=false to leave path unquoted"
        );
        assert_eq!(
            ordinary_fmt
                .stdout
                .split(|&byte| byte == b'\n')
                .filter(|line| line.starts_with(b"@@ "))
                .count(),
            1,
            "expected global diff.interHunkContext=5 to merge hunks"
        );

        let name = concat!(
            module_path!(),
            "::internal_diff_commands_pin_format_against_user_config"
        );
        let (_, name) = name.split_once("::").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(FIXTURE, &repo.0)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &config)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn internal_change_count_skips_repository_filters() {
        check_repository_filters_are_skipped(false);
    }

    #[cfg(unix)]
    #[test]
    fn external_change_count_skips_repository_filters() {
        check_repository_filters_are_skipped(true);
    }

    #[cfg(unix)]
    #[test]
    fn internal_change_count_refreshes_filters_from_worktree_includes() {
        let repo = TestRepository::new();
        repo.prepare_filter();
        repo.git(&["config", "--local", "extensions.worktreeConfig", "true"]);
        repo.git(&["config", "--worktree", "include.path", "filters.cfg"]);
        let included = repo.0.join(".git/filters.cfg");
        std::fs::write(&included, "").unwrap();
        assert_eq!(TestRepository::count(&repo.0, false), 1);

        std::fs::write(
            included,
            "[filter \"demo\"]\n    clean = \"touch .git/included-ran; cat\"\n",
        )
        .unwrap();
        let marker = repo.0.join(".git/included-ran");
        repo.git(&["status", "--porcelain"]);
        std::fs::remove_file(&marker).expect("ordinary Git ran the included filter");
        assert_eq!(TestRepository::count(&repo.0, false), 1);
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    #[test]
    fn internal_change_count_preserves_user_filters() {
        const FIXTURE: &str = "HERDR_TEST_CHANGE_COUNT_FILTER_FIXTURE";
        // Give Git an isolated user config without changing the test process's environment.
        if let Some(root) = std::env::var_os(FIXTURE) {
            use std::io::Write as _;

            let root = Path::new(&root);
            let marker = root.join(".git/user-filter-ran");
            assert_eq!(TestRepository::count(root, false), 0);
            std::fs::remove_file(&marker).expect("the user filter ran on an internal checkout");
            assert_eq!(TestRepository::count(root, true), 1);
            assert!(!marker.exists());

            // The repository owns this include even though its condition reads user config.
            let mut config = std::fs::OpenOptions::new()
                .append(true)
                .open(root.join(".git/config"))
                .unwrap();
            writeln!(
                config,
                "[includeIf \"hasconfig:remote.*.url:example:*\"]\n    path = filters.cfg"
            )
            .unwrap();
            std::fs::write(
                root.join(".git/filters.cfg"),
                "[filter \"demo\"]\n    clean = \"touch .git/included-ran; cat\"\n",
            )
            .unwrap();
            assert_eq!(TestRepository::count(root, false), 1);
            assert!(!marker.exists());
            assert!(!root.join(".git/included-ran").exists());
            return;
        }

        for setting in ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"] {
            let repo = TestRepository::new();
            repo.prepare_filter();
            let config = repo.0.join(".git/user.cfg");
            std::fs::write(
                &config,
                "[remote \"example\"]\n    url = example:repo\n\
                 [filter \"demo\"]\n    clean = \"touch .git/user-filter-ran; sed 's/.*/first/'\"\n",
            )
            .unwrap();
            let name = concat!(
                module_path!(),
                "::internal_change_count_preserves_user_filters"
            );
            let (_, name) = name.split_once("::").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env(FIXTURE, &repo.0)
                .env("GIT_CONFIG_NOSYSTEM", "0")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env(setting, &config)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{setting}: {stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn history_spends_its_commit_limit_only_on_non_merges() {
        let repo = TestRepository::new();
        repo.git(&["switch", "-qc", "side"]);
        std::fs::write(repo.0.join("second.txt"), "second\n").unwrap();
        repo.git(&["add", "second.txt"]);
        repo.git(&["commit", "-qm", "second"]);
        repo.git(&["switch", "-q", "main"]);
        repo.git(&["merge", "-q", "--no-ff", "-m", "merge", "side"]);
        let output = repo
            .run(Command::History, &[OsStr::new("HEAD"), OsStr::new("--")])
            .unwrap()
            .unwrap();
        let parents = repo.git(&["show", "-s", "--format=%P", "HEAD"]);
        assert!(
            !output
                .windows(parents.trim().len())
                .any(|window| window == parents.trim().as_bytes()),
            "merge was included"
        );
        assert!(output
            .windows(b"second.txt".len())
            .any(|window| window == b"second.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn blame_distinguishes_missing_paths_from_git_failures() {
        let repo = TestRepository::new();
        std::fs::write(repo.0.join("new.txt"), "new\n").unwrap();
        let blame = |path: &str| {
            repo.run(
                Command::Blame,
                &[
                    OsStr::new("-L"),
                    OsStr::new("1,1"),
                    OsStr::new("--"),
                    OsStr::new(path),
                ],
            )
        };
        assert!(GitFailure::is_missing(&blame("new.txt").unwrap_err()));
        assert!(blame("first.txt").unwrap().is_some());
        repo.git(&[
            "config",
            "--local",
            "blame.ignoreRevsFile",
            "missing-ignore-file",
        ]);
        let error = blame("first.txt").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!GitFailure::is_missing(&error));
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_blame_asks_head_for_a_file_of_exactly_that_name() {
        let repo = TestRepository::new();
        let held = ["tool/part.txt", "[ab].txt", ":(glob)held", "-dash"];
        std::fs::create_dir(repo.0.join("tool")).unwrap();
        for name in held {
            std::fs::write(repo.0.join(name), "held\n").unwrap();
        }
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-qm", "names"]);
        repo.git(&[
            "config",
            "--local",
            "blame.ignoreRevsFile",
            "missing-ignore-file",
        ]);
        let missing = |path: &str| {
            let args = ["-L", "1,1", "--", path].map(OsStr::new);
            GitFailure::is_missing(&repo.run(Command::Blame, &args).unwrap_err())
        };
        for name in held {
            assert!(!missing(name), "{name}");
        }
        // A folder is no file, and a pattern matches nothing but its name.
        for name in ["tool", "*.txt", ":(glob)*", "a.txt", "first.txt/part"] {
            assert!(missing(name), "{name}");
        }
        // Git that cannot answer does not say the file is missing.
        repo.git(&["config", "--local", "core.warnAmbiguousRefs", "unusable"]);
        assert!(!missing("[ab].txt"));
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_card_command_asks_whether_the_commit_is_missing() {
        let repo = TestRepository::new();
        let head = repo.git(&["rev-parse", "HEAD"]);
        let none = "1".repeat(head.trim().len());
        let missing = |command: Command, args: &[&str]| {
            let args: Vec<_> = args.iter().map(OsStr::new).collect();
            GitFailure::is_missing(&repo.run(command, &args).unwrap_err())
        };
        let head = head.trim();
        assert!(missing(Command::Message, &[&none]));
        assert!(missing(Command::IsAncestor, &[&none, head]));
        assert!(!missing(Command::IsAncestor, &[head, &none]));
        repo.git(&["config", "--local", "core.warnAmbiguousRefs", "unusable"]);
        assert!(!missing(Command::Message, &[head]));
        assert!(!missing(Command::IsAncestor, &[head, head]));
    }

    #[cfg(unix)]
    #[test]
    fn commit_patch_failure_does_not_hide_an_existing_commit() {
        let repo = TestRepository::new();
        let oid = repo.git(&["rev-parse", "HEAD"]);
        let args = [
            OsStr::new(oid.trim()),
            OsStr::new("--"),
            OsStr::new("first.txt"),
        ];
        for operation in [Command::CommitPatch, Command::CommitPatchAlone] {
            assert!(repo.run(operation, &args).unwrap().is_some());
        }
        repo.git(&["config", "--local", "diff.orderFile", "absent-order-file"]);
        for operation in [Command::CommitPatch, Command::CommitPatchAlone] {
            let error = repo.run(operation, &args).unwrap_err();
            assert!(!GitFailure::is_missing(&error), "{error}");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[cfg(unix)]
    #[test]
    fn both_commit_patch_commands_classify_an_unknown_revision_as_missing() {
        let repo = TestRepository::new();
        let args = [
            OsStr::new("0000000000000000000000000000000000000001"),
            OsStr::new("--"),
            OsStr::new("first.txt"),
        ];
        for operation in [Command::CommitPatch, Command::CommitPatchAlone] {
            let error = repo.run(operation, &args).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
            assert!(GitFailure::is_missing(&error));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_commit_file_command_asks_whether_the_commit_is_missing() {
        let repo = TestRepository::new();
        let head = repo.git(&["rev-parse", "HEAD"]);
        let tree = repo.git(&["rev-parse", "HEAD^{tree}"]);
        let (head, tree) = (head.trim(), tree.trim());
        let none = "1".repeat(head.len());
        let missing = |oid: &str| {
            let patch = |hunks| Command::CommitFilePatch { hunks };
            [
                (Command::CommitFiles, vec![oid, "--"]),
                (patch(false), vec![oid, "--", "old.txt", "first.txt"]),
                // A file that was not renamed has an option before its commit.
                (patch(false), vec!["--no-renames", oid, "--", "first.txt"]),
                (patch(true), vec!["--no-renames", oid, "--", "first.txt"]),
            ]
            .map(|(command, args)| {
                let args: Vec<_> = args.into_iter().map(OsStr::new).collect();
                GitFailure::is_missing(&repo.run(command, &args).unwrap_err())
            })
        };
        assert_eq!(missing(&none), [true; 4]);
        // Git holds the commit, and not the files it names.
        let object = repo
            .0
            .join(".git/objects")
            .join(&tree[..2])
            .join(&tree[2..]);
        std::fs::remove_file(object).unwrap();
        assert_eq!(missing(head), [false; 4]);
    }

    fn listed_work(folder: &str, query: Query, owner: &Arc<PaneFiles>) -> Work {
        static LISTING: OnceLock<Arc<Listing>> = OnceLock::new();
        Work {
            repo: Repository::for_test(Path::new(folder)),
            query,
            listing: LISTING.get_or_init(Arc::default).clone(),
            checkout_id: folder.to_owned(),
            owner: Arc::downgrade(owner),
            access: Arc::default(),
        }
    }

    fn confirmation() -> Query {
        Query::NamedBatch {
            words: Vec::new(),
            deadline: Instant::now() + JOB_LIMIT,
        }
    }

    /// A lane whose places are all taken, so nothing it queues starts.
    fn lane_with(running: &[(&str, Query)], owner: &Arc<PaneFiles>) -> Lane {
        let lane = Lane::default();
        let mut state = lane.state.lock().unwrap();
        state.running = JOBS;
        for (folder, query) in running {
            let flight = Arc::new(Flight::new(listed_work(folder, query.clone(), owner)));
            let slot = state.checkouts.entry(PathBuf::from(folder)).or_default();
            slot.running = Some(flight);
        }
        drop(state);
        lane
    }

    fn stopped(lane: &Lane) -> Vec<PathBuf> {
        let state = lane.state.lock().unwrap();
        let mut stopped: Vec<_> = state
            .checkouts
            .iter()
            .filter(|(_, slot)| {
                let job = slot.running.as_ref().unwrap();
                job.cancelled.load(Ordering::Acquire)
            })
            .map(|(root, _)| root.clone())
            .collect();
        stopped.sort();
        stopped
    }

    /// Asks one question over several checkouts.
    fn ask(lane: &Lane, folders: &[&str], pane: &Arc<PaneFiles>) {
        lane.make_way(&folders.iter().map(Path::new).collect());
        for folder in folders {
            let work = listed_work(folder, Query::Identify, pane);
            assert!(lane.queue_foreground(work).is_some());
        }
    }

    #[test]
    fn a_question_over_several_checkouts_stops_one_spare_job_of_a_full_lane() {
        let pane = Arc::new(PaneFiles::default());
        let list = || Query::List { count_only: false };
        let count = || Query::WorkList { count_only: true };
        for (jobs, wanted) in [
            // A confirmation goes before a work read.
            ([count(), confirmation(), list(), list()], Some("/1")),
            ([list(), list(), count(), list()], Some("/2")),
            // Reads that a request waits for keep their places.
            ([list(), list(), list(), list()], None),
            // The asked checkout is of no use until its own job ends.
            ([list(), confirmation(), list(), count()], Some("/3")),
        ] {
            let mut folders = ["/0", "/1", "/2", "/3"].into_iter();
            let running = jobs.map(|query| (folders.next().unwrap(), query));
            for asked in [["/3", "/asked", "/another"], ["/asked", "/another", "/3"]] {
                let lane = lane_with(&running, &pane);
                ask(&lane, &asked, &pane);
                let wanted: Vec<_> = wanted.into_iter().map(PathBuf::from).collect();
                assert_eq!(stopped(&lane), wanted, "{asked:?}");
            }
        }
    }

    #[test]
    fn a_question_stops_the_confirmations_on_its_checkouts_in_a_lane_with_room() {
        let pane = Arc::new(PaneFiles::default());
        let running = [
            ("/0", confirmation()),
            ("/1", confirmation()),
            ("/2", Query::WorkList { count_only: true }),
        ];
        let lane = lane_with(&running, &pane);
        ask(&lane, &["/asked", "/1", "/2"], &pane);
        assert_eq!(stopped(&lane), [PathBuf::from("/1")]);
    }

    #[test]
    fn a_work_list_replaces_a_waiting_count_no_other_open_pane_waits_for() {
        let pane = Arc::new(PaneFiles::default());
        let other = Arc::new(PaneFiles::default());
        let closed = Arc::new(PaneFiles::default());
        let list = || Query::WorkList { count_only: false };
        let count = || Query::WorkList { count_only: true };
        let held = || Query::List { count_only: false };
        let running = ["/0", "/1", "/2", "/3"].map(|folder| (folder, held()));
        let lane = lane_with(&running, &pane);
        let queue = |folder, query, owner| lane.queue_work(listed_work(folder, query, owner));
        let asked = queue("/asked", count(), &pane).unwrap();
        let shared = queue("/shared", count(), &pane).unwrap();
        queue("/shared", count(), &other);
        let next = queue("/next", count(), &pane).unwrap();
        let left = queue("/left", count(), &pane).unwrap();
        queue("/left", count(), &closed);
        closed.retire();

        let first = queue("/asked", list(), &pane).unwrap();
        let second = queue("/shared", list(), &pane).unwrap();
        let third = queue("/left", list(), &pane).unwrap();
        let superseded = |flight: &Flight| {
            flight
                .wait(Duration::ZERO)
                .is_some_and(|ready| matches!(ready.answer.as_ref(), Answer::Superseded))
        };
        assert!(superseded(&asked));
        assert!(superseded(&left));
        assert!(!superseded(&shared));
        let state = lane.state.lock().unwrap();
        let expected = [&first, &shared, &next, &third, &second];
        assert_eq!(state.work_queue.len(), expected.len());
        for (queued, expected) in state.work_queue.iter().zip(expected) {
            assert!(Arc::ptr_eq(queued, expected));
        }
    }
}
