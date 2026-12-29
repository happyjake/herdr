//! One question per pane. Each reachable work checkout has its own lane job.
use std::fmt;

use crate::api::schema::{PaneWorkSearch, PaneWorkSearchParams, WorkCheckout, WorkSearchGroup};

use super::super::git_lane::{Flight, Git, FAILED_READ_KEPT};
use super::super::work::{search_checkouts, SearchCheckout, SearchCheckouts};
use super::*;

const GROUP_ROWS: usize = 5;
const WRITE_MARGIN: Duration = Duration::from_millis(25);

pub(in crate::api::named_files) struct Question {
    pub(super) terms: Vec<String>,
    cancelled: AtomicBool,
    /// Whether background work has made room for this question's jobs. It
    /// does so once, however often the question is asked again.
    made_way: AtomicBool,
    jobs: Mutex<HashMap<PathBuf, Job>>,
}

impl fmt::Debug for Question {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Question").finish_non_exhaustive()
    }
}

impl Question {
    pub(super) fn new(terms: Vec<String>) -> Self {
        Self {
            terms,
            cancelled: AtomicBool::new(false),
            made_way: AtomicBool::new(false),
            jobs: Mutex::default(),
        }
    }

    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Ok(mut jobs) = self.jobs.try_lock() {
            jobs.clear();
        }
    }

    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

struct Job {
    repo: Repository,
    query: RankJob,
    listing: Weak<Listing>,
    flight: Arc<Flight>,
}

#[derive(Clone, Debug)]
pub(in crate::api::named_files::changes) struct RankJob {
    question: Weak<Question>,
    pub(in crate::api::named_files::changes) stamp: index::Stamp,
    policy_generation: u64,
    header: Option<WorkCheckout>,
}

impl PartialEq for RankJob {
    fn eq(&self, other: &Self) -> bool {
        self.question.ptr_eq(&other.question)
            && self.stamp == other.stamp
            && self.policy_generation == other.policy_generation
    }
}

impl Eq for RankJob {}

pub(in crate::api::named_files::changes) struct Ranked {
    matches: ranking::NameRanks,
    truncated: bool,
    took_ms: u64,
}

impl RankJob {
    pub(in crate::api::named_files::changes) fn wanted(&self) -> bool {
        self.question
            .upgrade()
            .is_some_and(|question| !question.cancelled())
    }

    pub(in crate::api::named_files::changes) fn run(
        &self,
        work: &Work,
        git: &Git<'_>,
        kept: Option<Ready>,
        fetched: &mut Option<(index::Stamp, Arc<Answer>)>,
    ) -> Answer {
        let start = Instant::now();
        let Some(policy) = work
            .listing
            .policy
            .get()
            .filter(|policy| policy.generation == self.policy_generation)
        else {
            return Answer::Superseded;
        };
        let rank = || -> io::Result<_> {
            let header = match &self.header {
                Some(header) => header.clone(),
                None => {
                    checkouts::read(git, &work.repo)?.search_header(&work.repo, &policy.policy)?
                }
            };
            let checkout = header.checkout.clone();
            git.publish_work_header((header, None));
            let indexed = match kept {
                Some(kept) => kept.answer,
                None => {
                    let indexed = Arc::new(index::read_paths(
                        work,
                        git,
                        self.stamp,
                        checkout,
                        Instant::now(),
                    )?);
                    if matches!(indexed.as_ref(), Answer::Indexed(_)) {
                        *fetched = Some((self.stamp, indexed.clone()));
                    }
                    indexed
                }
            };
            let Answer::Indexed(index) = indexed.as_ref() else {
                return Ok(Answer::Superseded);
            };
            let Some(question) = self
                .question
                .upgrade()
                .filter(|question| !question.cancelled())
            else {
                return Ok(Answer::Superseded);
            };
            let check = || {
                if question.cancelled() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                git.check()
            };
            let allowed = index::judge_in_job(index, &work.repo.root, &policy, git)?;
            log_ranking();
            #[cfg(debug_assertions)]
            if let Some(path) = std::env::var_os("HERDR_TEST_WORK_SEARCH_RANK_BARRIER") {
                while Path::new(&path).exists() {
                    check()?;
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            let matches = ranking::NameRanks::read(index, &allowed, &question.terms, check)?;
            check()?;
            if index::Stamp::read(&work.repo)? != self.stamp {
                return Ok(Answer::Superseded);
            }
            Ok(Answer::Ranked(Box::new(Ranked {
                matches,
                truncated: index.truncated,
                took_ms: ms(start.elapsed()),
            })))
        };
        let result = rank();
        if result.as_ref().is_err_and(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
            )
        }) {
            return Answer::Superseded;
        }
        work.checked_answer(result, &policy.policy, start)
    }
}

fn log_ranking() {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("HERDR_TEST_WORK_SEARCH_RANK_LOG") {
        use std::io::Write as _;
        if let Ok(mut log) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(log, "rank");
        }
    }
}

struct Group {
    checkout: SearchCheckout,
    flight: Option<Arc<Flight>>,
    stamp: Option<index::Stamp>,
    failed: bool,
}

impl Group {
    fn header(&self) -> Option<WorkCheckout> {
        self.checkout
            .header
            .clone()
            .or_else(|| Some(self.flight.as_ref()?.work_header()?.0.clone()))
    }

    fn ready(&self) -> Option<Ready> {
        self.flight.as_ref()?.wait(Duration::ZERO)
    }

    fn running(&self) -> bool {
        self.flight.is_some() && self.ready().is_none()
    }
}

fn queue(
    question: &Arc<Question>,
    listing: &Arc<Listing>,
    shared: &SharedNamedFiles,
    targets: Vec<SearchCheckout>,
    table: &Arc<PaneFiles>,
    policy_generation: u64,
) -> Vec<Group> {
    let mut groups: Vec<_> = targets
        .into_iter()
        .map(|checkout| {
            let stamp = index::Stamp::read(&checkout.repo).ok();
            Group {
                checkout,
                flight: None,
                stamp,
                failed: stamp.is_none(),
            }
        })
        .collect();
    let owner = Arc::downgrade(table);
    let mut jobs = question.jobs.lock().unwrap_or_else(PoisonError::into_inner);
    // A read this question no longer uses must not hold its checkout's place
    // in the lane until the lease ends.
    jobs.retain(|path, job| {
        let used = groups.iter().any(|group| group.checkout.repo.root == *path);
        if !used {
            job.flight.withdraw(&owner);
        }
        used
    });
    let mut warm = Vec::new();
    let mut cold = Vec::new();
    for group in &mut groups {
        if question.cancelled() {
            break;
        }
        let repo = &group.checkout.repo;
        let Some(stamp) = group.stamp else {
            continue;
        };
        let query = RankJob {
            question: Arc::downgrade(question),
            stamp,
            policy_generation,
            header: group.checkout.header.clone(),
        };
        let work = Work {
            checkout_id: checkout_id(&repo.root),
            repo: repo.clone(),
            query: Query::WorkSearch(query.clone()),
            listing: listing.clone(),
            owner: owner.clone(),
            access: shared.access.clone(),
        };
        let listing_ref = Arc::downgrade(listing);
        if let Some(job) = jobs.get(&repo.root).filter(|job| {
            job.query == query
                && job.repo == *repo
                && job.listing.ptr_eq(&listing_ref)
                && !job.flight.wait(Duration::ZERO).is_some_and(|ready| {
                    match ready.answer.as_ref() {
                        Answer::Superseded => true,
                        Answer::GitFailed(_) | Answer::RepositoryRefused => {
                            ready.finished.elapsed() >= FAILED_READ_KEPT
                        }
                        _ => false,
                    }
                })
        }) {
            job.flight.renew(&work);
            group.flight = Some(job.flight.clone());
            continue;
        }
        let scheduled = if shared.changes.holds_paths(repo, stamp) {
            &mut warm
        } else {
            &mut cold
        };
        scheduled.push((group, work, query, listing_ref));
    }
    let asked: HashSet<_> = warm
        .iter()
        .chain(&cold)
        .map(|(_, work, ..)| work.repo.root.as_path())
        .collect();
    if !asked.is_empty() && !question.made_way.swap(true, Ordering::AcqRel) {
        shared.changes.make_way(&asked);
    }
    // Let jobs with a held index use it before the cold reads can evict it.
    // Scheduling order has no effect on the order of groups in the reply.
    for (group, work, query, listing_ref) in warm.into_iter().chain(cold) {
        if question.cancelled() {
            break;
        }
        let repo = &group.checkout.repo;
        if let Some(replaced) = jobs.remove(&repo.root) {
            replaced.flight.withdraw(&owner);
        }
        if let Some(flight) = shared.changes.queue_foreground(work) {
            group.flight = Some(flight.clone());
            jobs.insert(
                repo.root.clone(),
                Job {
                    repo: repo.clone(),
                    query,
                    listing: listing_ref,
                    flight,
                },
            );
        }
    }
    if question.cancelled() {
        jobs.clear();
    }
    groups
}

fn not_known() -> PaneWorkSearch {
    PaneWorkSearch {
        groups: None,
        pending: None,
        more: None,
        partial: true,
        age_ms: 0,
        took_ms: 0,
        retry_ms: Some(RETRY_MS),
        reason: None,
    }
}

pub(in crate::api) fn handle_work_search(
    id: String,
    params: PaneWorkSearchParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    let start = Instant::now();
    let deadline = start + hold() - WRITE_MARGIN;
    let listing = shared.current();
    let Some(terms) = terms(&params.query) else {
        return failure(id, "invalid_params");
    };
    if !listing.config.enabled {
        return failure(id, "named_files_off");
    }
    let pane = params.pane_id;
    let (request, question) = shared.changes.searches.begin(&pane, Some(terms));
    let question = question.expect("a grouped search has terms");
    let resolver = {
        let shared = shared.clone();
        let listing = listing.clone();
        let api_tx = api_tx.clone();
        let id = id.clone();
        let cancelled = request.cancelled.clone();
        move || {
            let context = lookup_pane(id, pane, &api_tx)?;
            let listing = context.listing(&listing);
            let policy = listing.policy.get().ok_or(PrepareError::Pending)?;
            let SearchCheckouts {
                table,
                cwd,
                written,
                groups,
                pending,
                more,
            } = search_checkouts(&context, &listing, &shared.changes, deadline)?;
            if listing
                .policy
                .get()
                .is_none_or(|current| current.generation != policy.generation)
            {
                return Err(PrepareError::Pending);
            }
            {
                let mut held = table
                    .work_search
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if cancelled.load(Ordering::Acquire) {
                    return Err(PrepareError::Pending);
                }
                *held = Some(question.clone());
            }
            let groups = queue(
                &question,
                &listing,
                &shared,
                groups,
                &table,
                policy.generation,
            );
            let work_end = Instant::now();
            let wait = Hold {
                deadline: deadline - WRITE_MARGIN,
                cancelled: &|| cancelled.load(Ordering::Acquire),
            };
            while groups.iter().any(Group::running) {
                let Some(step) = wait.step() else { break };
                std::thread::sleep(step);
            }
            let render_start = Instant::now();
            if table.is_retired() {
                return Err(PrepareError::Error("pane_not_found"));
            }
            if !listing.current_under(&shared.current())
                || listing
                    .policy
                    .get()
                    .is_none_or(|current| current.generation != policy.generation)
                || cancelled.load(Ordering::Acquire)
            {
                return Err(PrepareError::Pending);
            }
            let mut response = render(
                &table,
                cwd.as_deref(),
                &policy,
                &written,
                &shared.changes,
                &listing,
                groups,
                pending,
                more,
                start,
                Hold { deadline, ..wait },
            );
            if response.groups.is_some() {
                response.took_ms += ms(work_end.duration_since(start) + render_start.elapsed());
            }
            Ok(response)
        }
    };
    let Some(receiver) = shared.changes.resolve(resolver) else {
        return failure(id, "changes_busy");
    };
    let cancelled = || request.cancelled.load(Ordering::Acquire);
    let wait = Hold {
        deadline,
        cancelled: &cancelled,
    };
    let answer = wait.wait(|step| match receiver.recv_timeout(step) {
        Ok(result) => Some(result),
        Err(mpsc::RecvTimeoutError::Timeout) => None,
        Err(mpsc::RecvTimeoutError::Disconnected) => Some(Err(PrepareError::Pending)),
    });
    if !shared.enabled() {
        return failure(id, "named_files_off");
    }
    let response = match answer {
        Some(Ok(response)) if !cancelled() && listing.current_under(&shared.current()) => response,
        Some(Err(PrepareError::Api(response))) => return response,
        Some(Err(PrepareError::Error(code))) => return failure(id, code),
        _ => not_known(),
    };
    reply(id, ResponseResult::PaneWorkSearch(response))
}

#[allow(clippy::too_many_arguments)]
fn render(
    table: &PaneFiles,
    cwd: Option<&Path>,
    snapshot: &Arc<PolicySnapshot>,
    written: &written::View,
    lane: &Lane,
    listing: &Arc<Listing>,
    groups: Vec<Group>,
    mut pending: usize,
    more: usize,
    start: Instant,
    hold: Hold<'_>,
) -> PaneWorkSearch {
    let policy = &snapshot.policy;
    let named_hold = Hold {
        deadline: hold.deadline - WRITE_MARGIN,
        ..hold
    };
    let mut rendered = Vec::new();
    let mut grants = Vec::new();
    let mut unavailable = false;
    let mut reason = None;
    let mut age_ms = 0;
    let mut took_ms = 0;
    let eligible: Vec<_> = groups
        .into_iter()
        .filter_map(|group| {
            let ready = group.ready();
            let answer = ready.as_ref().map(|ready| ready.answer.as_ref());
            if matches!(answer, Some(Answer::RepositoryRefused)) {
                return None;
            }
            let failed = group.failed || matches!(answer, Some(Answer::GitFailed(_)));
            let Some(checkout) = group.header() else {
                if failed {
                    if group.checkout.own {
                        reason = Some(ChangeListReason::GitFailed);
                    }
                } else if group.checkout.own {
                    unavailable = true;
                } else {
                    pending += 1;
                }
                return None;
            };
            let grant = checkouts::Grant::check(&group.checkout.repo, policy)?;
            Some((
                checkout,
                group.checkout.repo,
                ready,
                failed,
                group.stamp,
                group.checkout.own,
                grant,
            ))
        })
        .collect();
    if unavailable {
        return not_known();
    }
    let limit = if eligible.len() == 1 {
        ranking::SEARCH_LIMIT
    } else {
        GROUP_ROWS
    };
    let mut partial = pending > 0;
    for (checkout, repo, ready, failed, stamp, own, grant) in eligible {
        table.tree.remember_checkout(
            snapshot.generation,
            start,
            &grant,
            &checkout.checkout,
            own,
            None,
        );
        grants.push(grant);
        let mut group = WorkSearchGroup {
            checkout,
            files: None,
            total: None,
            truncated: false,
            reason: None,
        };
        match ready.as_ref().map(|ready| ready.answer.as_ref()) {
            Some(Answer::Ranked(ranked))
                if Instant::now() < hold.deadline && index::Stamp::read(&repo).ok() == stamp =>
            {
                let disk = OnDisk::new(policy, &repo.root);
                let changes = lane.changed_list(&repo, listing);
                let matches = ranked.matches.with_changes(changed_paths(changes.as_ref()));
                let matches = disk.keep(matches, |found| found.path, limit);
                let published = Publisher::in_checkout(
                    table,
                    &repo.root,
                    cwd.unwrap_or(&repo.root),
                    policy,
                    matches.iter().map(|found| found.path),
                );
                group.files = Some(
                    published.search_matches(table, matches, written, lane, snapshot, named_hold),
                );
                group.total = Some(ranked.matches.total());
                group.truncated = ranked.truncated;
                if let Some(ready) = &ready {
                    if ready.finished < start {
                        age_ms = age_ms.max(ms(start.duration_since(ready.finished)));
                    } else {
                        took_ms = took_ms.max(ranked.took_ms);
                    }
                }
            }
            _ if failed => group.reason = Some(ChangeListReason::GitFailed),
            _ => partial = true,
        }
        rendered.push(group);
    }
    table
        .checkouts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .grant(&grants);
    if rendered.is_empty() && !partial {
        reason = reason.or(Some(ChangeListReason::NoCheckout));
    }
    PaneWorkSearch {
        groups: Some(rendered),
        pending: Some(pending),
        more: Some(more),
        partial,
        age_ms,
        took_ms,
        retry_ms: partial.then_some(RETRY_MS),
        reason,
    }
}
