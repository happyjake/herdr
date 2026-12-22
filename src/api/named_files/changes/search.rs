pub(super) mod find;
pub(super) mod history;
pub(super) mod index;
mod ranking;
pub(super) mod work;

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex, PoisonError, Weak,
};
use std::time::{Duration, Instant};

use crate::api::{
    schema::{
        ChangeCheckout, ChangeListReason, CheckoutFile, FileSearchMatch, PaneFileRelated,
        PaneFileRelatedParams, PaneFileSearch, PaneFileSearchParams, PaneNameFind,
        PaneNameFindParams, RelatedHistoryFile, ResponseResult,
    },
    server::error_response_json,
    ApiRequestSender,
};

use crate::platform::named_file;

use super::super::{
    policy::{Policy, Refusal},
    policy_cache::PolicySnapshot,
    written, Listing, PaneFiles, SharedNamedFiles,
};
use super::checkout::{self, ms, Answer, Query, Work};
use super::git_lane::{Lane, Ready, Submission};
use super::repository::DiscoveryError;
use super::{
    checkout_id, checkouts, chosen_checkout, lookup_pane, remaining, reply, ChangedPath, Context,
    PrepareError, Repository, HOLD, RETRY_MS,
};

const POLL: Duration = Duration::from_millis(5);
const HISTORY_LIMIT: usize = 10;

/// What is left of a request's hold. Every wait within it goes through
/// [`Hold::wait`] or [`Hold::step`], so none runs past the deadline.
#[derive(Clone, Copy)]
pub(super) struct Hold<'a> {
    pub(super) deadline: Instant,
    pub(super) cancelled: &'a dyn Fn() -> bool,
}

impl Hold<'_> {
    pub(super) fn check(&self) -> io::Result<()> {
        match self.step() {
            Some(_) => Ok(()),
            None => Err(io::ErrorKind::TimedOut.into()),
        }
    }

    /// The longest the next wait may last: the smaller of a poll and what
    /// is left of the hold. `None` once it has run out or the request was
    /// cancelled.
    pub(super) fn step(&self) -> Option<Duration> {
        let left = remaining(self.deadline);
        if (self.cancelled)() || left.is_zero() {
            return None;
        }
        Some(left.min(POLL))
    }

    /// Calls `wait` with each step until it yields or the hold runs out.
    pub(super) fn wait<T>(&self, mut wait: impl FnMut(Duration) -> Option<T>) -> Option<T> {
        while let Some(step) = self.step() {
            if let Some(value) = wait(step) {
                return Some(value);
            }
        }
        None
    }
}

/// The judgment a row of `pane.changes` passes, made at answer time for every
/// path that is listed: the name, and what the path is on disk now. A kept
/// name verdict only filters the candidates; it never permits a listing.
struct OnDisk<'a> {
    policy: &'a Policy,
    root: &'a Path,
    judged: Cell<usize>,
}

impl<'a> OnDisk<'a> {
    fn new(policy: &'a Policy, root: &'a Path) -> Self {
        Self {
            policy,
            root,
            judged: Cell::new(0),
        }
    }

    /// The first `limit` items whose paths pass. However short the list, it
    /// looks at as many candidates as a search keeps: a folder replaced by a
    /// link can refuse a whole run of them.
    fn keep<T>(
        &self,
        items: impl IntoIterator<Item = T>,
        path: impl Fn(&T) -> &Path,
        limit: usize,
    ) -> Vec<T> {
        items
            .into_iter()
            .take(ranking::SEARCH_LIMIT + ranking::SURPLUS)
            .filter(|item| {
                self.judged.set(self.judged.get() + 1);
                checkout::allowed(self.policy, &self.root.join(path(item)), false)
            })
            .take(limit)
            .collect()
    }

    fn finish(&self) {
        test_log(&format!("disk {}", self.judged.get()));
    }
}

/// Counts a history read that failed, for the trace. No path is written.
fn history_failed() {
    static FAILURES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let failures = FAILURES.fetch_add(1, Ordering::Relaxed) + 1;
    tracing::info!(failures, "file history read failed");
}

/// Appends one line to the test-only judgment log, when a test names one.
fn test_log(line: &str) {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("HERDR_TEST_SEARCH_PASS_LOG") {
        use std::io::Write as _;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(file, "{line}");
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = line;
}

#[derive(Default)]
struct ActiveSearch {
    reply: Weak<AtomicBool>,
    question: Weak<work::Question>,
}

#[derive(Default)]
pub(super) struct Searches(Mutex<HashMap<String, ActiveSearch>>);

struct SearchRequest {
    searches: Arc<Searches>,
    pane: String,
    cancelled: Arc<AtomicBool>,
}

impl Searches {
    fn start(self: &Arc<Self>, pane: &str) -> SearchRequest {
        self.begin(pane, None).0
    }

    fn begin(
        self: &Arc<Self>,
        pane: &str,
        terms: Option<Vec<String>>,
    ) -> (SearchRequest, Option<Arc<work::Question>>) {
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut active = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        active.retain(|_, state| {
            state.question.strong_count() != 0 || state.reply.strong_count() != 0
        });
        let state = active.entry(pane.to_owned()).or_default();
        if let Some(previous) = state.reply.upgrade() {
            previous.store(true, Ordering::Release);
        }
        let previous = state.question.upgrade();
        let question = match (previous, terms) {
            (Some(previous), Some(terms)) if previous.terms == terms => Some(previous),
            (previous, terms) => {
                if let Some(previous) = previous {
                    previous.cancel();
                }
                terms.map(|terms| Arc::new(work::Question::new(terms)))
            }
        };
        state.reply = Arc::downgrade(&cancelled);
        state.question = question.as_ref().map_or_else(Weak::new, Arc::downgrade);
        (
            SearchRequest {
                searches: self.clone(),
                pane: pane.to_owned(),
                cancelled,
            },
            question,
        )
    }
}

impl Drop for SearchRequest {
    fn drop(&mut self) {
        let mut live = self
            .searches
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if live.get(&self.pane).is_some_and(|state| {
            state.reply.ptr_eq(&Arc::downgrade(&self.cancelled))
                && state.question.strong_count() == 0
        }) {
            live.remove(&self.pane);
        }
    }
}

pub(in crate::api) fn handle_search(
    id: String,
    params: PaneFileSearchParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    let Some(terms) = terms(&params.query) else {
        return failure(id, "invalid_params");
    };
    handle(
        id,
        params.pane_id,
        Request::Search(terms),
        params.checkout_id,
        api_tx,
        shared,
    )
}

fn terms(query: &str) -> Option<Vec<String>> {
    if query.len() > 128
        || query.chars().any(char::is_control)
        || query.split_whitespace().next().is_none()
    {
        return None;
    }
    Some(query.split_whitespace().map(str::to_lowercase).collect())
}

pub(in crate::api) fn handle_related(
    id: String,
    params: PaneFileRelatedParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    handle(
        id,
        params.pane_id,
        Request::Related(params.file_id),
        None,
        api_tx,
        shared,
    )
}

pub(in crate::api) fn handle_name_find(
    id: String,
    params: PaneNameFindParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    if !find::valid_name(&params.name) {
        return error_response_json(
            id,
            "invalid_params",
            "name must be 2 to 128 bytes of letters, digits, _ and $, with - and . not first"
                .into(),
        );
    }
    handle(
        id,
        params.pane_id,
        Request::Find {
            name: params.name,
            file: params.file_id,
        },
        None,
        api_tx,
        shared,
    )
}

enum Request {
    Search(Vec<String>),
    Related(String),
    Find { name: String, file: String },
}

struct Prepared {
    repo: Repository,
    grant: Option<checkouts::Grant>,
    own: bool,
    cwd: PathBuf,
    table: Arc<PaneFiles>,
    written: super::super::WrittenFamily,
    source: Option<PathBuf>,
    stamp: index::Stamp,
    changed: Option<Ready>,
    checkout: Option<ChangeCheckout>,
    submission: Submission,
    identify: Option<Submission>,
}

impl Prepared {
    fn is_current(
        &self,
        shared: &SharedNamedFiles,
        listing: &Arc<Listing>,
        policy: &PolicySnapshot,
    ) -> bool {
        !self.table.is_retired()
            && Arc::ptr_eq(&shared.current(), listing)
            && listing
                .policy
                .get()
                .is_some_and(|current| current.generation == policy.generation)
            && index::Stamp::read(&self.repo).ok() == Some(self.stamp)
    }
}

fn handle(
    id: String,
    pane: String,
    request: Request,
    checkout: Option<String>,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    let began = Instant::now();
    let deadline = began + hold();
    let listing = shared.current();
    if !listing.config.enabled {
        return failure(id, "named_files_off");
    }
    let search_request =
        matches!(request, Request::Search(_)).then(|| shared.changes.searches.start(&pane));
    let cancelled = || {
        search_request
            .as_ref()
            .is_some_and(|request| request.cancelled.load(Ordering::Acquire))
    };
    let hold = Hold {
        deadline,
        cancelled: &cancelled,
    };
    let kind = match &request {
        Request::Search(_) => None,
        Request::Related(file) | Request::Find { file, .. } => Some(file.clone()),
    };
    let resolver = {
        let shared = shared.clone();
        let listing = listing.clone();
        let api_tx = api_tx.clone();
        let id = id.clone();
        let cancelled = search_request.as_ref().map(|guard| guard.cancelled.clone());
        move || {
            prepare(
                id,
                pane,
                kind,
                checkout,
                &api_tx,
                &shared,
                listing,
                cancelled.as_deref(),
            )
        }
    };
    let Some(receiver) = shared.changes.resolve(resolver) else {
        return failure(id, "changes_busy");
    };
    let prepared = hold
        .wait(|step| match receiver.recv_timeout(step) {
            Ok(result) => Some(Some(result)),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => Some(None),
        })
        .flatten();
    let prepared = match prepared {
        Some(Ok(prepared)) => prepared,
        Some(Err(PrepareError::Api(response))) => return response,
        Some(Err(PrepareError::Error(code))) => return failure(id, code),
        Some(Err(PrepareError::NoCheckout(reason))) => return unavailable(id, &request, reason, 0),
        Some(Err(PrepareError::RepositoryRefused)) => {
            return unavailable(id, &request, ChangeListReason::NoCheckout, 0)
        }
        Some(Err(PrepareError::Pending)) | None => return pending(id, &request, None),
    };
    let identify = prepared
        .identify
        .as_ref()
        .and_then(|identify| identify.flight.as_ref());
    let known = || {
        prepared
            .submission
            .flight
            .as_ref()
            .and_then(|flight| flight.checkout())
            .or_else(|| identify?.checkout())
            .or(prepared.checkout.as_ref())
            .cloned()
    };
    let cached = prepared.submission.kept.is_some();
    let answer = prepared.submission.kept.clone().or_else(|| {
        let flight = prepared.submission.flight.as_ref()?;
        hold.wait(|step| flight.wait(step))
    });
    if cancelled() {
        return pending(id, &request, known());
    }
    if prepared.table.is_retired() {
        return failure(id, "pane_not_found");
    }
    let current = shared.current();
    if !current.config.enabled {
        return failure(id, "named_files_off");
    }
    if !Arc::ptr_eq(&listing, &current) {
        return pending(id, &request, known());
    }
    let Some(ready) = answer else {
        return pending(id, &request, known());
    };
    let index = match ready.answer.as_ref() {
        Answer::Indexed(index) => index,
        Answer::GitFailed(took) => {
            return unavailable(id, &request, ChangeListReason::GitFailed, *took)
        }
        Answer::RepositoryRefused => {
            return unavailable(id, &request, ChangeListReason::NoCheckout, 0)
        }
        _ => return pending(id, &request, known()),
    };
    let age = if cached {
        ms(ready.finished.elapsed())
    } else {
        0
    };
    let start = Instant::now();
    let checkout = match known() {
        Some(checkout) => checkout,
        None => {
            // The path list is held but the checkout's facts are not: wait
            // for the job that learns them, within the hold.
            let Some(flight) = identify else {
                return pending(id, &request, None);
            };
            let learned = flight.checkout().cloned().map(Ok).or_else(|| {
                hold.wait(|step| {
                    if let Some(checkout) = flight.checkout() {
                        return Some(Ok(checkout.clone()));
                    }
                    Some(match flight.wait(step)?.answer.as_ref() {
                        Answer::Identified(checkout) => Ok((**checkout).clone()),
                        Answer::GitFailed(took) => Err(Some((ChangeListReason::GitFailed, *took))),
                        Answer::RepositoryRefused => Err(Some((ChangeListReason::NoCheckout, 0))),
                        _ => Err(None),
                    })
                })
            });
            let learned = learned.unwrap_or(Err(None));
            match learned {
                Ok(checkout) => checkout,
                Err(Some((reason, took))) => return unavailable(id, &request, reason, took),
                Err(None) => return pending(id, &request, None),
            }
        }
    };
    let Some(policy) = listing.policy.get() else {
        return pending(id, &request, Some(checkout));
    };
    let check = || hold.check();
    let current = {
        let shared = shared.clone();
        let listing = listing.clone();
        let generation = policy.generation;
        move || {
            Arc::ptr_eq(&shared.current(), &listing)
                && listing
                    .policy
                    .get()
                    .is_some_and(|policy| policy.generation == generation)
        }
    };
    let verdicts = index::verdicts(&ready.answer, &prepared.repo.root, &policy, current, hold);
    let allowed = match verdicts {
        Ok(allowed) => allowed,
        Err(_) => return pending(id, &request, Some(checkout)),
    };
    match &request {
        Request::Search(terms) => {
            let changed = changed_paths(prepared.changed.as_ref());
            let Ok((matches, total)) = ranking::search(index, &allowed, terms, &changed, check)
            else {
                return pending(id, &request, Some(checkout));
            };
            let disk = OnDisk::new(&policy.policy, &prepared.repo.root);
            let matches = disk.keep(matches, |found| found.path, ranking::SEARCH_LIMIT);
            if check().is_err() || !prepared.is_current(shared, &listing, &policy) {
                return pending(id, &request, Some(checkout));
            }
            disk.finish();
            let paths = matches.iter().map(|found| found.path);
            let published = Publisher::new(&prepared, &policy.policy, paths);
            let written = prepared.written.view(&listing);
            let files = published.search_matches(
                &prepared.table,
                matches,
                &written,
                &shared.changes,
                &policy,
                hold,
            );
            if cancelled() || !Arc::ptr_eq(&shared.current(), &listing) {
                return pending(id, &request, Some(checkout));
            }
            if let Some(grant) = &prepared.grant {
                prepared.table.tree.remember_checkout(
                    policy.generation,
                    began,
                    grant,
                    &checkout,
                    prepared.own,
                    None,
                );
            }
            reply(
                id,
                ResponseResult::PaneFileSearch(PaneFileSearch {
                    checkout: Some(checkout),
                    files,
                    total,
                    partial: false,
                    age_ms: age,
                    took_ms: ms(start.elapsed()) + if cached { 0 } else { index.took_ms },
                    retry_ms: None,
                    reason: None,
                    truncated: index.truncated,
                }),
            )
        }
        Request::Find { name, .. } => {
            let result = find::FindRequest {
                prepared: &prepared,
                listing: &listing,
                shared,
                checkout,
                policy: &policy,
            }
            .finish(name, index, &allowed, hold);
            match result {
                Ok(response) => reply(id, ResponseResult::PaneNameFind(response)),
                Err(PrepareError::NoCheckout(reason)) => unavailable(id, &request, reason, 0),
                Err(PrepareError::Error(code)) => failure(id, code),
                Err(_) => pending(id, &request, known()),
            }
        }
        Request::Related(_) => {
            let result = RelatedRequest {
                prepared: &prepared,
                listing: &listing,
                shared,
                age,
                start,
                checkout,
                policy: &policy,
            }
            .finish(index, &allowed, hold);
            match result {
                Ok(response) => reply(id, ResponseResult::PaneFileRelated(response)),
                Err(PrepareError::Error(code)) => failure(id, code),
                Err(PrepareError::NoCheckout(reason)) => unavailable(id, &request, reason, 0),
                _ => pending(id, &request, known()),
            }
        }
    }
}

fn hold() -> Duration {
    // The cancellation proof can observe a reply well before its hold
    // expires even when its test server is scheduled slowly.
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var_os("HERDR_TEST_SEARCH_HOLD_MS")
        .and_then(|value| value.to_str()?.parse::<u64>().ok())
    {
        return Duration::from_millis(ms.clamp(250, 2000));
    }
    HOLD
}

fn prepare(
    id: String,
    pane: String,
    file: Option<String>,
    checkout: Option<String>,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
    listing: Arc<Listing>,
    cancelled: Option<&AtomicBool>,
) -> Result<Prepared, PrepareError> {
    let context = lookup_pane(id, pane, api_tx)?;
    let table = context
        .table
        .upgrade()
        .filter(|table| !table.is_retired())
        .ok_or(PrepareError::Error("pane_not_found"))?;
    let (repo, cwd, source) = match file.as_deref() {
        Some(file) => {
            let file = resolve_file(&context, &table, file, &listing)?;
            (file.repo, file.cwd, Some(file.path))
        }
        None => {
            let policy = listing.policy.get().ok_or(PrepareError::Pending)?;
            let (repo, cwd) =
                chosen_checkout(&context, &table, checkout.as_deref(), &policy.policy)?;
            (repo, cwd, None)
        }
    };
    if cancelled.is_some_and(|token| token.load(Ordering::Acquire)) {
        return Err(PrepareError::Pending);
    }
    let stamp = index::Stamp::read(&repo)
        .map_err(|_| PrepareError::NoCheckout(ChangeListReason::GitFailed))?;
    let changed = shared.changes.changed_list(&repo, &listing);
    let grant = listing
        .policy
        .get()
        .and_then(|policy| checkouts::Grant::check(&repo, &policy.policy));
    let own = grant.is_some()
        && listing
            .policy
            .get()
            .is_some_and(|policy| context.is_own_checkout(&repo, &policy.policy));
    let checkout = shared.changes.known_checkout(&repo);
    let submission = shared
        .changes
        .submit(Work {
            checkout_id: checkout_id(&repo.root),
            repo: repo.clone(),
            query: Query::Index(stamp),
            listing: listing.clone(),
            owner: context.table.clone(),
            access: shared.access.clone(),
        })
        .ok_or(PrepareError::Error("changes_busy"))?;
    // A held path list does not hold the checkout's facts: learn them when
    // none are held that are still valid, or join a list that is reading them.
    let identify = if checkout.is_none() && submission.kept.is_some() {
        Some(
            shared
                .changes
                .submit(Work {
                    checkout_id: checkout_id(&repo.root),
                    repo: repo.clone(),
                    query: Query::Identify,
                    listing,
                    owner: context.table,
                    access: shared.access.clone(),
                })
                .ok_or(PrepareError::Error("changes_busy"))?,
        )
    } else {
        None
    };
    Ok(Prepared {
        repo,
        grant,
        own,
        cwd,
        table,
        written: context.written,
        source,
        stamp,
        changed,
        checkout,
        submission,
        identify,
    })
}

/// A file id of a pane's table with its checkout and its path there.
pub(super) struct ResolvedFile {
    pub(super) repo: Repository,
    pub(super) cwd: PathBuf,
    pub(super) path: PathBuf,
    pub(super) link_facts: Option<crate::platform::named_file::Facts>,
}

/// Resolves a file id of the pane's table. A changed file's id names its
/// own checkout, settled through the reach judgment before the file is
/// looked at: one the pane may not use now answers as no checkout. A named
/// file is taken in the pane's own checkout.
pub(super) fn resolve_file(
    context: &Context,
    table: &Arc<PaneFiles>,
    file: &str,
    listing: &Listing,
) -> Result<ResolvedFile, PrepareError> {
    let listed = table
        .lookup_for_open(file)
        .filter(|lookup| !matches!(lookup.scope, super::super::FileScope::Flat(_)))
        .ok_or(PrepareError::Error("file_unknown"))?;
    let snapshot = listing.policy.get().ok_or(PrepareError::Pending)?;
    let policy = &snapshot.policy;
    let source = listed.file;
    if listed.scope == super::super::FileScope::Link {
        use super::super::open::Failure;
        let link_facts = match super::super::links::judge_file(&source, policy) {
            Ok(judged) => Some(judged.facts),
            Err(Failure::Gone) if named_file::is_missing_without_links(&source.canonical) => None,
            Err(failure) => return Err(PrepareError::Error(failure.code())),
        };
        let (repo, cwd) = super::reached_link(table, context, &source.canonical, policy)
            .ok_or(PrepareError::Error("file_refused"))?;
        let path = source
            .canonical
            .strip_prefix(&repo.root)
            .map(Path::to_path_buf)
            .map_err(|_| PrepareError::Error("file_refused"))?;
        return Ok(ResolvedFile {
            repo,
            cwd,
            path,
            link_facts,
        });
    }
    let changed_id = file.starts_with("g_");
    let changed_checkout = if changed_id {
        table
            .changed_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .lookup(file)
            .map(|changed| {
                let cwd = context.working_folder();
                checkouts::reached(table, context, cwd.as_deref(), &changed.checkout, policy)
                    .map(|repo| (repo, cwd))
                    .ok_or(PrepareError::NoCheckout(ChangeListReason::NoCheckout))
            })
            .transpose()?
    } else {
        None
    };
    // A found file is judged as a row of the change list is. A missing file
    // is accepted only when no link lies on its path.
    if changed_id
        && (!policy.allows_file_alias(&source)
            || !checkout::allowed(policy, &source.canonical, false))
    {
        return Err(PrepareError::Error("file_refused"));
    }
    let spelling = if changed_id {
        source.canonical
    } else {
        source.spelling
    };
    let source = match policy.judge_open(&spelling) {
        Ok(_) if changed_id => spelling,
        Ok(judged) => judged.canonical,
        Err(rejected)
            if matches!(rejected.reason, Refusal::Gone)
                && named_file::is_missing_without_links(&spelling) =>
        {
            spelling
        }
        Err(_) => return Err(PrepareError::Error("file_refused")),
    };
    let (repo, cwd) = match changed_checkout {
        Some((repo, cwd)) => {
            let cwd = cwd.unwrap_or_else(|| repo.root.clone());
            (repo, cwd)
        }
        None => lies_in(context, table, &source, policy)?,
    };
    let path = source
        .strip_prefix(&repo.root)
        .map(Path::to_path_buf)
        .map_err(|_| PrepareError::NoCheckout(ChangeListReason::NoCheckout))?;
    Ok(ResolvedFile {
        repo,
        cwd,
        path,
        link_facts: None,
    })
}

/// The checkout a named file lies in: the nearest repository at or above
/// it. The pane's own checkout answers as it always has; another one only
/// while the pane reaches it.
fn lies_in(
    context: &Context,
    table: &PaneFiles,
    source: &Path,
    policy: &Policy,
) -> Result<(Repository, PathBuf), PrepareError> {
    let no_checkout = || PrepareError::NoCheckout(ChangeListReason::NoCheckout);
    let folder = source.parent().ok_or_else(no_checkout)?;
    let nearest = Repository::discover(folder, policy).map_err(|error| match error {
        DiscoveryError::Invalid => PrepareError::NoCheckout(ChangeListReason::GitFailed),
        DiscoveryError::Missing | DiscoveryError::Refused => no_checkout(),
    })?;
    let cwd = context.working_folder();
    let own = cwd
        .as_deref()
        .and_then(|cwd| Repository::discover(cwd, policy).ok());
    if let (Some(own), Some(cwd)) = (own, &cwd) {
        if own.root == nearest.root {
            return Ok((own, cwd.clone()));
        }
    }
    let repo = checkouts::reached(table, context, cwd.as_deref(), &nearest.root, policy)
        .ok_or_else(no_checkout)?;
    let cwd = cwd.unwrap_or_else(|| repo.root.clone());
    Ok((repo, cwd))
}

fn changed_paths(changed: Option<&Ready>) -> HashSet<&Path> {
    match changed.map(|ready| ready.answer.as_ref()) {
        Some(Answer::Listed(report)) => report
            .rows
            .iter()
            .map(|row| row.target.path.as_path())
            .collect(),
        _ => HashSet::new(),
    }
}

struct RelatedRequest<'a> {
    prepared: &'a Prepared,
    listing: &'a Arc<Listing>,
    shared: &'a SharedNamedFiles,
    age: u64,
    start: Instant,
    checkout: ChangeCheckout,
    policy: &'a PolicySnapshot,
}

impl RelatedRequest<'_> {
    fn finish(
        self,
        index: &index::Index,
        allowed: &[bool],
        hold: Hold<'_>,
    ) -> Result<PaneFileRelated, PrepareError> {
        let check = || hold.check();
        let Self {
            prepared,
            listing,
            shared,
            age,
            start,
            checkout,
            policy,
        } = self;
        let source = prepared
            .source
            .as_deref()
            .ok_or(PrepareError::NoCheckout(ChangeListReason::NoCheckout))?;
        let position = index
            .locate(source)
            .ok_or(PrepareError::NoCheckout(ChangeListReason::NoCheckout))?;
        if !allowed[position] {
            return Err(PrepareError::Error("file_refused"));
        }
        let nearby = ranking::neighbours(index, allowed, source, check)
            .map_err(|_| PrepareError::Pending)?;
        let disk = OnDisk::new(&policy.policy, &prepared.repo.root);
        let nearby = ranking::Neighbours {
            pair: disk.keep(nearby.pair, |path| path, ranking::PAIR_LIMIT),
            folder: disk.keep(nearby.folder, |path| path, ranking::FOLDER_LIMIT),
            folder_total: nearby.folder_total,
        };
        // The history read is waited for within the hold, as the path list
        // is. A read that fails ends the waiting with an empty list.
        let head = history::Head::read(&prepared.repo);
        let history = match &head {
            Ok(head) if *head != history::Head::Unborn => shared
                .changes
                .submit(Work {
                    checkout_id: checkout.id.clone(),
                    repo: prepared.repo.clone(),
                    query: Query::Together {
                        path: source.to_path_buf(),
                        head: head.clone(),
                    },
                    listing: listing.clone(),
                    owner: Arc::downgrade(&prepared.table),
                    access: shared.access.clone(),
                })
                .and_then(|submission| {
                    submission.kept.map(|ready| (ready, true)).or_else(|| {
                        // A read that finishes after the hold is left out.
                        let flight = submission.flight?;
                        hold.wait(|step| flight.wait(step))
                            .map(|ready| (ready, false))
                    })
                }),
            _ => None,
        };
        let answer = history
            .as_ref()
            .map(|(ready, kept)| (ready.answer.as_ref(), *kept));
        let together = match (&head, answer) {
            (Ok(history::Head::Unborn), _) => Some(Vec::new()),
            (_, Some((Answer::History(history), _))) => Some(disk.keep(
                history.paths.iter().filter_map(|(path, count)| {
                    let position = index.locate(path)?;
                    allowed[position].then_some((path.as_path(), *count))
                }),
                |(path, _)| path,
                HISTORY_LIMIT,
            )),
            (Err(_), _) => {
                history_failed();
                Some(Vec::new())
            }
            (_, Some((Answer::GitFailed(_) | Answer::RepositoryRefused, kept))) => {
                if !kept {
                    history_failed();
                }
                Some(Vec::new())
            }
            _ => None,
        };
        // The history wait may use the rest of the hold; what follows it
        // is bounded by the listed entries.
        if !prepared.is_current(shared, listing, policy) {
            return Err(PrepareError::Pending);
        }
        disk.finish();
        let paths = nearby
            .pair
            .iter()
            .chain(&nearby.folder)
            .copied()
            .chain(together.iter().flatten().map(|(path, _)| *path));
        let published = Publisher::new(prepared, &policy.policy, paths);
        let partial = together.is_none();
        Ok(PaneFileRelated {
            checkout: Some(checkout),
            pair: Some(
                nearby
                    .pair
                    .into_iter()
                    .filter_map(|path| published.file(path))
                    .collect(),
            ),
            together: together.map(|peers| {
                peers
                    .into_iter()
                    .filter_map(|(path, count)| {
                        Some(RelatedHistoryFile {
                            file: published.file(path)?,
                            count,
                        })
                    })
                    .collect()
            }),
            folder: Some(
                nearby
                    .folder
                    .into_iter()
                    .filter_map(|path| published.file(path))
                    .collect(),
            ),
            folder_total: Some(nearby.folder_total),
            partial,
            age_ms: age,
            took_ms: ms(start.elapsed()),
            retry_ms: partial.then_some(RETRY_MS),
            reason: None,
        })
    }
}

struct Publisher<'a> {
    root: &'a Path,
    cwd: &'a Path,
    policy: &'a Policy,
    ids: HashMap<&'a Path, String>,
}

impl<'a> Publisher<'a> {
    fn new(
        prepared: &'a Prepared,
        policy: &'a Policy,
        paths: impl Iterator<Item = &'a Path>,
    ) -> Self {
        Self::in_checkout(
            &prepared.table,
            &prepared.repo.root,
            &prepared.cwd,
            policy,
            paths,
        )
    }

    fn in_checkout(
        pane: &PaneFiles,
        root: &'a Path,
        cwd: &'a Path,
        policy: &'a Policy,
        paths: impl Iterator<Item = &'a Path>,
    ) -> Self {
        let mut table = pane
            .changed_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut ids = HashMap::new();
        for path in paths {
            if ids.contains_key(path) {
                continue;
            }
            if let Some(id) = table.remember(ChangedPath {
                checkout: root.to_path_buf(),
                path: path.to_path_buf(),
                spelling: None,
            }) {
                ids.insert(path, id);
            }
        }
        table.evict_oldest_except(ids.values().map(String::as_str));
        Self {
            root,
            cwd,
            policy,
            ids,
        }
    }

    fn file(&self, path: &Path) -> Option<CheckoutFile> {
        let id = self.ids.get(path)?.clone();
        let full = self.root.join(path);
        let printed = match full.strip_prefix(self.cwd) {
            Ok(relative) => relative.to_string_lossy().into_owned(),
            Err(_) => self.policy.display_path(&full),
        };
        Some(CheckoutFile {
            id,
            path: path.to_string_lossy().into_owned(),
            printed,
        })
    }

    fn search_matches(
        &self,
        pane: &PaneFiles,
        matches: Vec<ranking::Match<'_>>,
        written: &written::View,
        lane: &Lane,
        policy: &Arc<PolicySnapshot>,
        hold: Hold<'_>,
    ) -> Vec<FileSearchMatch> {
        let mut files = Vec::with_capacity(matches.len());
        let mut candidates = Vec::new();
        let named = hold
            .check()
            .is_ok()
            .then(|| pane.ids.lock().unwrap_or_else(PoisonError::into_inner));
        for found in matches {
            let Some(file) = self.file(found.path) else {
                continue;
            };
            let path = self.root.join(found.path);
            let position = files.len();
            files.push(FileSearchMatch {
                file,
                named: None,
                changed: found.changed,
                written: written.contains(&path),
            });
            if let Some((id, entry)) = named.as_ref().and_then(|table| {
                let id = table.by_path.get(&path)?;
                Some((id.clone(), table.by_id.get(id)?.clone()))
            }) {
                candidates.push((position, path, id, entry));
            }
        }
        drop(named);
        if candidates.is_empty() || hold.check().is_err() {
            return files;
        }

        // A stalled file judgment can use the rest of the hold without delaying the rows.
        let policy = policy.clone();
        let deadline = hold.deadline;
        let Some(checked) = lane.resolve(move || {
            candidates
                .into_iter()
                .take_while(|_| Instant::now() < deadline)
                .filter_map(|(position, path, id, entry)| {
                    let file = entry.judged(&policy.policy)??;
                    (file.canonical == path).then_some((position, id))
                })
                .collect::<Vec<_>>()
        }) else {
            return files;
        };
        let found = hold
            .wait(|step| match checked.recv_timeout(step) {
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                result => Some(result.ok()),
            })
            .flatten();
        if hold.check().is_ok() {
            for (position, id) in found.into_iter().flatten() {
                files[position].named = Some(id);
            }
        }
        files
    }
}

fn pending(id: String, request: &Request, checkout: Option<ChangeCheckout>) -> String {
    reply(
        id,
        match request {
            Request::Search(_) => ResponseResult::PaneFileSearch(PaneFileSearch {
                checkout,
                files: Vec::new(),
                total: 0,
                partial: true,
                age_ms: 0,
                took_ms: 0,
                retry_ms: Some(RETRY_MS),
                reason: None,
                truncated: false,
            }),
            Request::Find { .. } => ResponseResult::PaneNameFind(PaneNameFind {
                checkout,
                matches: Vec::new(),
                total: 0,
                total_capped: false,
                partial: true,
                age_ms: 0,
                took_ms: 0,
                retry_ms: Some(RETRY_MS),
                reason: None,
            }),
            Request::Related(_) => ResponseResult::PaneFileRelated(PaneFileRelated {
                checkout,
                pair: None,
                together: None,
                folder: None,
                folder_total: None,
                partial: true,
                age_ms: 0,
                took_ms: 0,
                retry_ms: Some(RETRY_MS),
                reason: None,
            }),
        },
    )
}

fn unavailable(id: String, request: &Request, reason: ChangeListReason, took_ms: u64) -> String {
    reply(
        id,
        match request {
            Request::Search(_) => ResponseResult::PaneFileSearch(PaneFileSearch {
                checkout: None,
                files: Vec::new(),
                total: 0,
                partial: false,
                age_ms: 0,
                took_ms,
                retry_ms: None,
                reason: Some(reason),
                truncated: false,
            }),
            Request::Find { .. } => ResponseResult::PaneNameFind(PaneNameFind {
                checkout: None,
                matches: Vec::new(),
                total: 0,
                total_capped: false,
                partial: false,
                age_ms: 0,
                took_ms,
                retry_ms: None,
                reason: Some(reason),
            }),
            Request::Related(_) => ResponseResult::PaneFileRelated(PaneFileRelated {
                checkout: None,
                pair: Some(Vec::new()),
                together: Some(Vec::new()),
                folder: Some(Vec::new()),
                folder_total: Some(0),
                partial: false,
                age_ms: 0,
                took_ms,
                retry_ms: None,
                reason: Some(reason),
            }),
        },
    )
}

fn failure(id: String, code: &str) -> String {
    let message = match code {
        "invalid_params" => {
            "query must contain 1 to 128 bytes, a non-space character, and no control characters"
        }
        "file_unknown" => "the file id is unknown for this pane",
        "file_refused" => "the file is not available for hand-over",
        _ => return super::failure(id, code),
    };
    error_response_json(id, code, message.into())
}

pub(super) fn read_record(input: &mut impl BufRead, record: &mut Vec<u8>) -> io::Result<bool> {
    const RECORD_LIMIT: usize = 16 * 1024;
    record.clear();
    let count = io::Read::take(&mut *input, RECORD_LIMIT as u64).read_until(0, record)?;
    if count == 0 {
        return Ok(false);
    }
    if record.pop() != Some(0) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_known_file_is_pending_until_the_reloaded_policy_is_published() {
        let table = Arc::new(PaneFiles::default());
        let id = table
            .changed_ids
            .lock()
            .unwrap()
            .remember(ChangedPath {
                checkout: PathBuf::new(),
                path: PathBuf::from("file.txt"),
                spelling: None,
            })
            .unwrap();
        let context = Context {
            probe: None,
            cwd: None,
            table: Arc::downgrade(&table),
            family: Vec::new(),
            written: super::super::super::WrittenFamily::default(),
        };
        let resolved = resolve_file(&context, &table, &id, &Listing::default());
        assert!(matches!(resolved, Err(PrepareError::Pending)));
    }

    #[test]
    fn hold_wait_is_never_asked_to_outlast_the_hold() {
        let open = || false;
        let left = Duration::from_millis(2);
        let hold = Hold {
            deadline: Instant::now() + left,
            cancelled: &open,
        };
        let mut asked = Vec::new();
        // A stand-in that stalls for every step it is given.
        let got = hold.wait(|step| {
            asked.push(step);
            std::thread::sleep(step);
            None::<()>
        });
        assert_eq!(got, None);
        assert!(!asked.is_empty());
        assert!(asked.iter().all(|step| *step <= left), "{asked:?}");

        let spent = Hold {
            deadline: Instant::now(),
            cancelled: &open,
        };
        let mut called = false;
        let got = spent.wait(|_| {
            called = true;
            Some(())
        });
        assert_eq!(got, None);
        assert!(!called);
        assert!(spent.check().is_err());
    }
}
