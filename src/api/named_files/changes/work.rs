//! A pane's checkout sections and their independent background reads.
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::api::schema::{
    ChangeKind, ChangeListReason, PaneWork, PaneWorkParams, ResponseResult, WorkCheckout,
    WorkReason, WorkSection, WrittenState,
};
use crate::api::ApiRequestSender;

use super::super::{written::View, Listing, PaneFiles, SharedNamedFiles};
use super::checkouts::{self, Walk};
use super::git_lane::{Flight, Lane, Ready, WorkEvidence};
use super::repository::{Project, Repository};
use super::{
    checkout_id, failure, file_rows_from, ms, remaining, reply, Answer, Context, FamilyPane,
    PrepareError, Query, Work, HOLD, RETRY_MS,
};

mod named;
pub(in crate::api::named_files) use named::NamedDiscovery;

const SECTION_LIMIT: usize = 12;
const FILE_LIMIT: usize = 500;
const SECTION_FILE_LIMIT: usize = 100;
// Matches the age at which the pane.changes client needs a newer answer.
const OWN_FRESH_FOR: Duration = Duration::from_secs(2);
const SECTION_REFRESH_MS: u64 = 15_000;
const NAMED_REFRESH_MS: u64 = 60_000;

struct Candidate {
    repo: Repository,
    own: bool,
    in_reach: bool,
    independently_reached: bool,
    panes: Vec<FamilyPane>,
    named: Option<Arc<named::Checkout>>,
    written_at: Option<Instant>,
}

impl Candidate {
    fn new(repo: Repository) -> Self {
        Self {
            repo,
            own: false,
            in_reach: true,
            independently_reached: true,
            panes: Vec::new(),
            named: None,
            written_at: None,
        }
    }

    fn started(&self) -> bool {
        !self.panes.is_empty()
    }

    fn definite(&self) -> bool {
        self.own || self.started()
    }

    fn named_in(&self, ready: Option<&Ready>) -> bool {
        let Some(Answer::Listed(report)) = ready.map(|ready| ready.answer.as_ref()) else {
            return false;
        };
        self.named
            .as_ref()
            .is_some_and(|named| named.matches(&report.work_paths))
    }

    fn written_in(&self, ready: Option<&Ready>, view: &View) -> bool {
        let Some(Answer::Listed(report)) = ready.map(|ready| ready.answer.as_ref()) else {
            return false;
        };
        view.matches(&self.repo.root, &report.work_paths)
    }

    fn still_named(
        &self,
        ready: Option<&Ready>,
        table: &PaneFiles,
        policy: &super::policy::Policy,
    ) -> bool {
        let Some(Answer::Listed(report)) = ready.map(|ready| ready.answer.as_ref()) else {
            return false;
        };
        self.named.as_ref().is_some_and(|named| {
            named.still_named(
                &report.work_paths,
                table,
                policy,
                self.independently_reached,
            )
        })
    }
}

struct Prepared {
    main: Option<Arc<Project>>,
    blocked: Vec<crate::api::schema::BlockedCheckout>,
    named: Option<bool>,
    cwd: Option<PathBuf>,
    table: Arc<PaneFiles>,
    candidates: BTreeMap<PathBuf, Candidate>,
    resolving: bool,
    discovery_pending: bool,
    written: View,
    reach: checkouts::Reach,
    judged_at: Instant,
    named_at: Option<Instant>,
}

fn candidates(
    context: &Context,
    listing: &Arc<Listing>,
    deadline: Option<Instant>,
    strict_reach: bool,
) -> Result<Prepared, PrepareError> {
    let table = context
        .table
        .upgrade()
        .filter(|table| !table.is_retired())
        .ok_or(PrepareError::Error("pane_not_found"))?;
    let policy = &listing.policy.get().ok_or(PrepareError::Pending)?.policy;
    let judged_at = Instant::now();
    let cwd = context.working_folder();
    let (family, resolving) = match deadline {
        Some(deadline) => resolve_family(context, listing, deadline),
        None => (checkouts::resolve_family(context, policy), false),
    };
    let written = context.written.view(listing);
    let written_repos = written.repos();
    // Admission already confirmed every record for this external main
    // checkout. The final grant and Git jobs still check it independently.
    let main = context.reach.main();
    let mut reach = match main.and_then(|project| project.main.as_ref()) {
        Some(repo) if policy.judge_place(&repo.root).as_ref().ok() == Some(&repo.root) => {
            checkouts::from_family(Some(repo.clone()), &family)
        }
        _ => checkouts::family_reach(cwd.as_deref(), &family, policy),
    };
    checkouts::add_written_reach(
        &mut reach,
        written_repos.iter().map(|candidate| candidate.repo.clone()),
    );
    let has_names = table.has_named_files() || table.tree.has_opened_folders();
    let discovered = if !has_names {
        named::Discovered {
            found: None,
            pending: false,
        }
    } else if deadline.is_some() {
        table
            .named_discovery
            .discover(reach.clone(), &table, listing)
    } else {
        named::Discovered {
            found: Some(Arc::new(collect_named(reach.clone(), &table, listing))),
            pending: false,
        }
    };
    let mut named_at = Some(judged_at);
    if strict_reach {
        // Search checks the current cap even when the Named membership
        // discovery is still supplying its earlier snapshot.
        checkouts::add_named_reach(&mut reach, &table, policy, None);
    } else if has_names {
        named_at = discovered.found.as_ref().and_then(|named| named.judged_at);
        if let Some(named) = &discovered.found {
            checkouts::extend_named_reach(&mut reach, &named.repositories, &table, policy);
        }
    }
    let candidates = section_candidates(
        family,
        &reach,
        written_repos,
        discovered.found.as_ref().map(|named| &named.candidates),
    );
    let named = if strict_reach {
        None
    } else {
        table.has_named_row(
            &written,
            policy,
            discovered.found.as_ref().map(|found| &found.changed_rows),
        )
    };
    Ok(Prepared {
        main: main.cloned(),
        blocked: context.reach.blocked().to_vec(),
        named,
        cwd,
        table,
        candidates,
        resolving: resolving || context.reach.partial() || written.incomplete,
        discovery_pending: discovered.pending,
        written,
        reach,
        judged_at,
        named_at,
    })
}

fn section_candidates(
    family: Vec<(Repository, FamilyPane)>,
    reach: &checkouts::Reach,
    written: Vec<super::super::written::WrittenRepo>,
    named: Option<&named::Candidates>,
) -> BTreeMap<PathBuf, Candidate> {
    let independent: HashSet<_> = reach
        .own
        .iter()
        .chain(&reach.family)
        .chain(&reach.written)
        .map(|repo| &repo.common_dir)
        .collect();
    let mut candidates = BTreeMap::new();
    if let Some(own) = reach.own.clone() {
        candidates
            .entry(own.root.clone())
            .or_insert_with(|| Candidate::new(own))
            .own = true;
    }
    for (repo, pane) in family {
        let in_reach = reach.own.as_ref().is_some_and(|own| own.root == repo.root)
            || reach.family.iter().any(|started| started.root == repo.root);
        let candidate = candidates
            .entry(repo.root.clone())
            .or_insert_with(|| Candidate {
                in_reach,
                ..Candidate::new(repo)
            });
        if candidate.panes.len() < 3 {
            candidate.panes.push(pane);
        }
    }
    for written in written {
        if independent.contains(&written.repo.common_dir) {
            let candidate = candidates
                .entry(written.repo.root.clone())
                .or_insert_with(|| Candidate::new(written.repo));
            candidate.written_at = Some(written.observed);
        }
    }
    if let Some(named) = named {
        for (root, checkout) in named {
            if !reach
                .repositories
                .iter()
                .any(|repo| repo.common_dir == checkout.repo.common_dir)
            {
                continue;
            }
            let candidate = candidates.entry(root.clone()).or_insert_with(|| Candidate {
                independently_reached: independent.contains(&checkout.repo.common_dir),
                ..Candidate::new(checkout.repo.clone())
            });
            candidate.in_reach = true;
            candidate.named = Some(checkout.clone());
        }
    }
    candidates
}

fn collect_named(
    mut reach: checkouts::Reach,
    table: &PaneFiles,
    listing: &Listing,
) -> named::Found {
    let judged_at = Instant::now();
    #[cfg(debug_assertions)]
    if std::env::var_os("HERDR_TEST_WORK_NAMED_WALK_DELAY").is_some()
        && std::env::var_os("HOME")
            .is_some_and(|home| PathBuf::from(home).join("slow-named-walk").is_file())
    {
        std::thread::sleep(Duration::from_millis(230));
    }
    let Some(policy) = listing.policy.get() else {
        return named::Found::default();
    };
    let policy = &policy.policy;
    checkouts::add_named_reach(&mut reach, table, policy, None);
    let mut changed_rows = HashMap::new();
    named::Found {
        candidates: named_members(&reach, table, policy, |seq, path| {
            changed_rows.insert(seq, path);
        }),
        changed_rows,
        repositories: reach.named,
        judged_at: Some(judged_at),
    }
}

fn named_members(
    reach: &checkouts::Reach,
    table: &PaneFiles,
    policy: &super::policy::Policy,
    mut changed: impl FnMut(u64, Option<PathBuf>),
) -> named::Candidates {
    let commons: HashSet<_> = reach
        .repositories
        .iter()
        .map(|repo| &repo.common_dir)
        .collect();
    let mut candidates = BTreeMap::new();
    let mut repos = HashMap::new();
    let mut walk = Walk::new(policy);
    for entry in table.named_entries() {
        let Some(judged) = entry.judged(policy) else {
            changed(entry.seq, None);
            continue;
        };
        let canonical = judged
            .as_ref()
            .map_or(&entry.original.canonical, |file| &file.canonical);
        if canonical != &entry.file.canonical {
            changed(entry.seq, Some(canonical.clone()));
        }
        let Some(root) = canonical.parent().and_then(|folder| walk.root_of(folder)) else {
            continue;
        };
        let repo = repos.entry(root.clone()).or_insert_with(|| {
            checkouts::may_give(&root, policy)
                .ok()
                .filter(|repo| commons.contains(&repo.common_dir))
        });
        let Some(repo) = repo else { continue };
        let Ok(path) = canonical.strip_prefix(&repo.root) else {
            continue;
        };
        candidates
            .entry(root)
            .or_insert_with(|| named::Checkout::new(repo.clone()))
            .add(
                path.to_owned(),
                entry.original.canonical.clone(),
                entry.seq,
                entry.named_at,
            );
    }
    candidates
        .into_iter()
        .map(|(root, checkout)| (root, Arc::new(checkout)))
        .collect()
}

type ResolveFolder = Box<dyn FnOnce() + Send>;

fn folders() -> &'static std::sync::mpsc::SyncSender<ResolveFolder> {
    static POOL: std::sync::OnceLock<std::sync::mpsc::SyncSender<ResolveFolder>> =
        std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let (send, receive) = std::sync::mpsc::sync_channel::<ResolveFolder>(256);
        let receive = Arc::new(std::sync::Mutex::new(receive));
        for _ in 0..4 {
            let receive = receive.clone();
            let _ = crate::thread_spawn::spawn_named("herdr-work-folder", move || loop {
                let next = receive
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .recv();
                match next {
                    Ok(probe) => probe(),
                    Err(_) => break,
                }
            });
        }
        send
    })
}

fn resolve_family(
    context: &Context,
    listing: &Arc<Listing>,
    deadline: Instant,
) -> (Vec<(Repository, FamilyPane)>, bool) {
    let (send, receive) = std::sync::mpsc::channel();
    let limit = (Instant::now() + Duration::from_millis(100)).min(deadline);
    let mut incomplete = 0;
    for pane in &context.reach.family {
        let pane = pane.clone();
        let listing = listing.clone();
        let send = send.clone();
        let task = Box::new(move || {
            if Instant::now() >= limit {
                return;
            }
            let checks = super::repository::Checks::until(limit);
            let resolved = (|| {
                let policy = &listing.policy.get()?.policy;
                let cwd = pane.working_folder()?;
                let repo = checkouts::discover_for_pane(&cwd, policy)?;
                Some((repo, pane))
            })();
            if !checks.incomplete() {
                let _ = send.send(resolved);
            }
        });
        if folders().try_send(task).is_ok() {
            incomplete += 1;
        }
    }
    let dropped = incomplete != context.reach.family.len();
    drop(send);
    let mut family = Vec::new();
    while incomplete != 0 {
        let Ok(entry) = receive.recv_timeout(remaining(limit)) else {
            break;
        };
        family.extend(entry);
        incomplete -= 1;
    }
    family.sort_unstable_by_key(|(_, pane)| Reverse(pane.order));
    (family, dropped || incomplete != 0)
}

pub(super) fn marks(
    context: &Context,
    listing: &Arc<Listing>,
    lane: &Lane,
) -> (HashSet<PathBuf>, Vec<PathBuf>) {
    let Ok(prepared) = candidates(context, listing, None, false) else {
        return (HashSet::new(), Vec::new());
    };
    let Some(policy) = listing.policy.get() else {
        return (HashSet::new(), Vec::new());
    };
    marked_roots(
        prepared.candidates,
        &prepared.written,
        &prepared.table,
        &policy.policy,
        listing,
        lane,
    )
}

pub(super) fn marks_for_checkouts(
    family: Vec<(Repository, FamilyPane)>,
    reach: &checkouts::Reach,
    written: &View,
    table: &PaneFiles,
    policy: &super::policy::Policy,
    listing: &Arc<Listing>,
    lane: &Lane,
) -> (HashSet<PathBuf>, Vec<PathBuf>) {
    let named = named_members(reach, table, policy, |_, _| {});
    let candidates = section_candidates(family, reach, written.repos(), Some(&named));
    marked_roots(candidates, written, table, policy, listing, lane)
}

fn marked_roots(
    candidates: BTreeMap<PathBuf, Candidate>,
    written: &View,
    table: &PaneFiles,
    policy: &super::policy::Policy,
    listing: &Arc<Listing>,
    lane: &Lane,
) -> (HashSet<PathBuf>, Vec<PathBuf>) {
    let entries: Vec<_> = candidates
        .into_values()
        .filter(|candidate| candidate.in_reach)
        .filter_map(|candidate| {
            let evidence = lane.work_evidence(&candidate.repo, listing);
            (candidate.definite()
                || candidate.named_in(evidence.listed.as_ref())
                || candidate.written_in(evidence.listed.as_ref(), written))
            .then_some(Entry {
                candidate,
                evidence,
                flight: None,
                running: false,
                wants: false,
            })
        })
        .collect();
    let changed = changed_roots(&entries, table, policy);
    let work = entries
        .into_iter()
        .map(|entry| entry.candidate.repo.root)
        .collect();
    (work, changed)
}

fn changed_roots(
    entries: &[Entry],
    table: &PaneFiles,
    policy: &super::policy::Policy,
) -> Vec<PathBuf> {
    let mut changed: Vec<_> = entries
        .iter()
        .filter_map(|entry| {
            let candidate = &entry.candidate;
            if candidate.in_reach
                && candidate.still_named(entry.evidence.listed.as_ref(), table, policy)
            {
                Some((
                    Reverse(candidate.named.as_ref()?.newest_at(table)),
                    candidate.repo.root.clone(),
                ))
            } else {
                None
            }
        })
        .collect();
    changed.sort_unstable();
    changed.into_iter().map(|(_, root)| root).collect()
}

pub(super) struct SearchCheckout {
    pub(super) repo: Repository,
    pub(super) own: bool,
    pub(super) header: Option<WorkCheckout>,
}

pub(super) struct SearchCheckouts {
    pub(super) table: Arc<PaneFiles>,
    pub(super) cwd: Option<PathBuf>,
    pub(super) written: View,
    pub(super) groups: Vec<SearchCheckout>,
    pub(super) pending: usize,
    pub(super) more: usize,
}

pub(super) fn search_checkouts(
    context: &Context,
    listing: &Arc<Listing>,
    lane: &Lane,
    deadline: Instant,
) -> Result<SearchCheckouts, PrepareError> {
    let prepared = candidates(context, listing, Some(deadline), true)?;
    let policy = &listing.policy.get().ok_or(PrepareError::Pending)?.policy;
    let mut pending = usize::from(prepared.resolving || prepared.discovery_pending);
    let mut more = 0;
    let mut entries: Vec<_> = prepared
        .candidates
        .into_values()
        .filter_map(|candidate| {
            if !candidate.in_reach {
                more += 1;
                return None;
            }
            let evidence = lane.work_evidence(&candidate.repo, listing);
            if evidence.refused() {
                return None;
            }
            if !candidate.definite()
                && !candidate.written_in(evidence.listed.as_ref(), &prepared.written)
                && !candidate.still_named(evidence.listed.as_ref(), &prepared.table, policy)
            {
                pending += usize::from(
                    evidence.listed.is_none() && lane.list_in_progress(&candidate.repo, listing),
                );
                return None;
            }
            (checkouts::may_give(&candidate.repo.root, policy)
                .ok()
                .as_ref()
                == Some(&candidate.repo))
            .then_some(Entry {
                candidate,
                evidence,
                flight: None,
                running: false,
                wants: false,
            })
        })
        .collect();
    entries.sort_unstable_by_key(order);
    more += entries.len().saturating_sub(section_limit());
    let groups = entries
        .into_iter()
        .take(section_limit())
        .map(|entry| SearchCheckout {
            header: entry
                .evidence
                .display_header(None)
                .map(|(header, _)| header),
            own: entry.candidate.own,
            repo: entry.candidate.repo,
        })
        .collect();
    Ok(SearchCheckouts {
        table: prepared.table,
        cwd: prepared.cwd,
        written: prepared.written,
        groups,
        pending,
        more,
    })
}

struct Entry {
    candidate: Candidate,
    evidence: WorkEvidence,
    flight: Option<Arc<Flight>>,
    running: bool,
    wants: bool,
}

struct Queued {
    main: Option<Arc<Project>>,
    blocked: Vec<crate::api::schema::BlockedCheckout>,
    named: Option<bool>,
    cwd: Option<PathBuf>,
    table: Arc<PaneFiles>,
    entries: Vec<Entry>,
    resolving: bool,
    discovery_pending: bool,
    written: View,
    reach: checkouts::Reach,
    judged_at: Instant,
    named_at: Option<Instant>,
}

fn read_number(var: &str, default: u64) -> u64 {
    if cfg!(debug_assertions) {
        if let Some(value) = std::env::var_os(var).and_then(|val| val.to_str()?.parse::<u64>().ok())
        {
            return value.clamp(1, default);
        }
    }
    default
}

fn section_limit() -> usize {
    read_number("HERDR_TEST_WORK_SECTION_LIMIT", SECTION_LIMIT as u64) as usize
}

fn section_fresh_for(own: bool) -> Duration {
    if own {
        OWN_FRESH_FOR
    } else {
        Duration::from_millis(read_number(
            "HERDR_TEST_WORK_SECTION_REFRESH_MS",
            SECTION_REFRESH_MS,
        ))
    }
}

/// Whether a checkout is due for a read: one in a `place` of the list after a
/// short while, any other after a minute or a new name or write in it, and
/// either as soon as another request finds changes in a clean one.
fn refresh_needed(entry: &Entry, count_only: bool, place: bool, named_at: Option<Instant>) -> bool {
    let candidate = &entry.candidate;
    let Some(read) = entry.evidence.work_read else {
        return true;
    };
    if entry.evidence.newly_changed() {
        return true;
    }
    if place {
        let Some(kept) = &entry.evidence.latest else {
            return true;
        };
        match kept.answer.as_ref() {
            Answer::RepositoryRefused if candidate.own => return true,
            Answer::Listed(_)
                if entry.evidence.header.is_none() || (!count_only && kept.count_only) =>
            {
                return true
            }
            _ => {}
        }
        read.elapsed() >= section_fresh_for(candidate.own)
    } else {
        let age = read_number("HERDR_TEST_WORK_NAMED_REFRESH_MS", NAMED_REFRESH_MS);
        read.elapsed() >= Duration::from_millis(age) || named_at.is_some_and(|at| at > read)
    }
}

/// Starts the reads that are due, for a bounded number of checkouts at a
/// time: first those in the list, then those never read, newest pane first,
/// then the ones read longest ago. The bound lies below the number of
/// checkouts whose answers the lane keeps. Until its first turn a checkout
/// started from the pane is only counted in the reply's `more`, and one that
/// was merely named or written to is not shown at all.
fn queue(
    prepared: Prepared,
    count_only: bool,
    shared: &SharedNamedFiles,
    listing: &Arc<Listing>,
) -> Queued {
    let mut entries: Vec<_> = prepared
        .candidates
        .into_values()
        .map(|candidate| {
            let evidence = shared.changes.work_evidence(&candidate.repo, listing);
            Entry {
                candidate,
                evidence,
                flight: None,
                running: false,
                wants: false,
            }
        })
        .collect();
    entries.sort_unstable_by_key(order);
    let mut work = 0;
    let mut due = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let candidate = &entry.candidate;
        if !candidate.in_reach {
            continue;
        }
        let section = candidate.definite()
            || candidate.named_in(entry.evidence.listed.as_ref())
            || candidate.written_in(entry.evidence.listed.as_ref(), &prepared.written);
        let shown = section && !entry.evidence.refused();
        work += usize::from(shown);
        let place = candidate.own || (shown && work <= section_limit());
        // A section beyond the limit is only counted. The time of its last
        // change decides whether it takes another's place.
        let count_only = count_only || (section && !place);
        let named_at = candidate
            .named
            .as_ref()
            .and_then(|named| named.newest_at(&prepared.table))
            .map(|at| at.time);
        if refresh_needed(entry, count_only, place, named_at.max(candidate.written_at)) {
            let read = entry.evidence.work_read.filter(|_| !place);
            due.push((!place, read, index, count_only));
        }
    }
    // The index keeps the order of the list among equals.
    due.sort_unstable();
    for (_, _, index, count_only) in due.into_iter().take(checkouts::limit()) {
        let entry = &mut entries[index];
        entry.wants = true;
        entry.flight = queue_listing(
            &entry.candidate.repo,
            &prepared.table,
            shared,
            listing,
            count_only,
        );
    }
    Queued {
        main: prepared.main,
        blocked: prepared.blocked,
        named: prepared.named,
        cwd: prepared.cwd,
        table: prepared.table,
        entries,
        resolving: prepared.resolving,
        discovery_pending: prepared.discovery_pending,
        written: prepared.written,
        reach: prepared.reach,
        judged_at: prepared.judged_at,
        named_at: prepared.named_at,
    }
}

fn queue_listing(
    repo: &Repository,
    table: &Arc<PaneFiles>,
    shared: &SharedNamedFiles,
    listing: &Arc<Listing>,
    count_only: bool,
) -> Option<Arc<Flight>> {
    shared.changes.queue_work(Work {
        checkout_id: checkout_id(&repo.root),
        repo: repo.clone(),
        query: Query::WorkList { count_only },
        listing: listing.clone(),
        owner: Arc::downgrade(table),
        access: shared.access.clone(),
    })
}

/// The place of a checkout in the list. A change without a time, such as a
/// deletion, comes after the dated ones and before the clean checkouts.
fn order(
    entry: &Entry,
) -> (
    bool,
    bool,
    bool,
    Reverse<Option<u64>>,
    bool,
    Reverse<u32>,
    String,
) {
    let answer = entry
        .evidence
        .latest
        .as_ref()
        .map(|ready| ready.answer.as_ref());
    let counted = matches!(answer, Some(Answer::Listed(_) | Answer::GitFailed(_)));
    (
        !entry.candidate.own,
        !counted,
        !entry.evidence.holds_work(),
        Reverse(entry.evidence.changed_ms()),
        !counted && !entry.candidate.started(),
        Reverse(if counted {
            0
        } else {
            entry.candidate.panes.first().map_or(0, |pane| pane.order)
        }),
        checkout_id(&entry.candidate.repo.root),
    )
}

fn not_known(id: String, written: Option<WrittenState>) -> String {
    reply(
        id,
        ResponseResult::PaneWork(PaneWork {
            blocked: Vec::new(),
            folder: None,
            named: None,
            sections: None,
            total: None,
            hidden: None,
            pending: None,
            more: None,
            partial: true,
            age_ms: 0,
            took_ms: 0,
            retry_ms: Some(RETRY_MS),
            reason: None,
            written: written.filter(|status| *status != WrittenState::None),
            outside: None,
        }),
    )
}

pub(in crate::api) fn handle_work(
    id: String,
    params: PaneWorkParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    let start = Instant::now();
    let deadline = start + HOLD - Duration::from_millis(8);
    let listing = shared.current();
    if !listing.config.enabled {
        return failure(id, "named_files_off");
    }
    let shared_copy = shared.clone();
    let resolve = shared
        .changes
        .pane_request(&id, &params.pane_id, api_tx, &listing, deadline);
    let count_only = params.count_only;
    let written = Arc::new(OnceLock::new());
    let capture = written.clone();
    let Some(receiver) = resolve.resolve(move |context, snapshot| {
        if let Some(owner) = context.table.upgrade() {
            context.written.watch_outside(&owner, &snapshot);
        }
        context.written.kick(&snapshot);
        let _ = capture.set(context.written.clone());
        let prepared = candidates(
            &context,
            &snapshot,
            Some(deadline - Duration::from_millis(20)),
            false,
        )?;
        let queued = queue(prepared, count_only, &shared_copy, &snapshot);
        let table = queued.table.clone();
        let result = finish_work(queued, start, deadline, count_only, &shared_copy, &snapshot);
        Ok((table, result))
    }) else {
        return failure(id, "changes_busy");
    };
    let (table, result) = match receiver.recv_timeout(remaining(deadline)) {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(PrepareError::Api(response))) => return response,
        Ok(Err(PrepareError::Error(code))) => return failure(id, code),
        _ => {
            return not_known(
                id,
                written
                    .get()
                    .filter(|_| !count_only)
                    .and_then(|family| family.view(&listing).status()),
            )
        }
    };
    if table.is_retired() {
        return failure(id, "pane_not_found");
    }
    if !Arc::ptr_eq(&listing, &shared.current()) {
        return if shared.enabled() {
            not_known(id, None)
        } else {
            failure(id, "named_files_off")
        };
    }
    match result {
        Some(result) => reply(id, ResponseResult::PaneWork(result)),
        None => not_known(
            id,
            written
                .get()
                .filter(|_| !count_only)
                .and_then(|family| family.view(&listing).status()),
        ),
    }
}

fn finish_work(
    mut queued: Queued,
    start: Instant,
    deadline: Instant,
    count_only: bool,
    shared: &SharedNamedFiles,
    listing: &Arc<Listing>,
) -> Option<PaneWork> {
    let work_start = Instant::now();
    // A cold own query that took a confirmation's place can finish its
    // comparison in this reply. Keep the rendering margin if Git is slow.
    if let Some(flight) = queued
        .entries
        .iter()
        .find(|entry| entry.candidate.own && entry.evidence.latest.is_none())
        .and_then(|entry| entry.flight.as_ref())
        .filter(|flight| flight.reclaimed_confirmation)
    {
        let _ = flight.wait(remaining(deadline).saturating_sub(Duration::from_millis(20)));
    }
    // An existing own answer can be served immediately. On a cold request
    // let the lane publish its header while independent jobs make progress.
    if let Some(own) = queued.entries.iter().find(|entry| {
        entry.candidate.own
            && entry.evidence.header.is_none()
            && !entry.evidence.latest.as_ref().is_some_and(|ready| {
                matches!(
                    ready.answer.as_ref(),
                    Answer::RepositoryRefused | Answer::GitFailed(_)
                )
            })
    }) {
        while own.flight.as_ref().is_some_and(|flight| {
            flight.work_header().is_none() && flight.wait(Duration::ZERO).is_none()
        }) && remaining(deadline) > Duration::from_millis(5)
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        if !own.flight.as_ref().is_some_and(|flight| {
            flight.work_header().is_some()
                || flight.wait(Duration::ZERO).is_some_and(|ready| {
                    matches!(
                        ready.answer.as_ref(),
                        Answer::RepositoryRefused | Answer::GitFailed(_)
                    )
                })
        }) {
            return None;
        }
    }
    let own_wait = work_start.elapsed();
    for entry in &mut queued.entries {
        // A completed flight publishes its evidence before signaling. Read
        // its state first so this reply can never pair an earlier empty
        // evidence snapshot with a later observation that work has settled.
        entry.running = entry
            .flight
            .as_ref()
            .is_some_and(|flight| flight.wait(Duration::ZERO).is_none());
        entry.evidence = shared.changes.work_evidence(&entry.candidate.repo, listing);
    }
    queued.entries.sort_unstable_by_key(order);
    let mut result = render(queued, shared, listing, count_only, deadline)?;
    result.took_ms = ms(start.elapsed().saturating_sub(own_wait));
    Some(result)
}

fn render(
    queued: Queued,
    shared: &SharedNamedFiles,
    listing: &Arc<Listing>,
    count_only: bool,
    deadline: Instant,
) -> Option<PaneWork> {
    let Queued {
        main,
        blocked,
        named,
        cwd,
        table,
        entries,
        resolving,
        discovery_pending,
        written,
        reach,
        judged_at,
        named_at,
    } = queued;
    let snapshot = listing.policy.get()?;
    let policy = &snapshot.policy;
    let mut sections = Vec::new();
    let mut grants = Vec::new();
    let mut headers = Vec::new();
    let relative_changed = changed_roots(&entries, &table, policy);
    let mut pending = usize::from(discovery_pending);
    let mut more = 0;
    let mut work = 0;
    let mut total = 0;
    let mut hidden = 0;
    let mut partial = resolving;
    let mut reason = None;
    let mut left = read_number("HERDR_TEST_WORK_FILES_LIMIT", FILE_LIMIT as u64) as usize;
    let per_section = read_number(
        "HERDR_TEST_WORK_SECTION_FILES_LIMIT",
        SECTION_FILE_LIMIT as u64,
    ) as usize;
    for entry in entries {
        let running = entry.running;
        let candidate = entry.candidate;
        if !candidate.in_reach {
            more += 1;
            continue;
        }
        let held = entry.evidence.latest.as_ref();
        let answer = held.map(|ready| ready.answer.as_ref());
        if matches!(answer, Some(Answer::RepositoryRefused)) {
            continue;
        }
        let named = candidate.named_in(entry.evidence.listed.as_ref());
        let agent_wrote = candidate.written_in(entry.evidence.listed.as_ref(), &written);
        // Only a first read can add a section. A repeated one is not worth
        // a quick retry, even when the lane has dropped the last answer.
        let first_read = held.is_none() && entry.evidence.work_read.is_none();
        if !candidate.definite() && !named && !agent_wrote {
            if first_read {
                pending += usize::from(running);
                partial |= entry.wants;
            }
            continue;
        }
        work += 1;
        if work > section_limit() {
            more += 1;
            if first_read {
                pending += usize::from(running);
                partial |= entry.wants;
            }
            continue;
        }
        let header = entry.evidence.display_header(
            entry
                .flight
                .as_ref()
                .and_then(|flight| flight.work_header()),
        );
        let Some((header, ahead)) = header else {
            if matches!(answer, Some(Answer::GitFailed(_))) {
                if candidate.own {
                    reason = Some(ChangeListReason::GitFailed);
                }
            } else {
                pending += usize::from(running);
                partial = true;
            }
            continue;
        };
        // An unfinished grant affects this section alone.
        let _checks = super::repository::Checks::until(deadline);
        let grant = match checkouts::Grant::recheck(&candidate.repo, policy, main.as_deref()) {
            Ok(grant) => grant,
            Err(error) => {
                partial |= matches!(error, super::DiscoveryError::Changing);
                continue;
            }
        };
        if !candidate.definite()
            && !agent_wrote
            && !candidate.still_named(entry.evidence.listed.as_ref(), &table, policy)
        {
            continue;
        }
        let why = [
            (candidate.own, WorkReason::Own),
            (candidate.started(), WorkReason::Started),
            (named, WorkReason::Named),
            (agent_wrote, WorkReason::Written),
        ]
        .into_iter()
        .filter_map(|(yes, why)| yes.then_some(why))
        .collect();
        headers.push((candidate.repo.root.clone(), header.checkout.clone()));
        let mut section = WorkSection {
            checkout: header,
            why,
            panes: candidate.panes.into_iter().map(|pane| pane.pane).collect(),
            total: None,
            hidden: None,
            ahead: None,
            changed_ms: None,
            age_ms: None,
            files: None,
            cut: None,
            reason: None,
            agent: None,
        };
        match answer {
            Some(Answer::Listed(report)) => {
                partial |= held.is_some_and(|ready| {
                    ready.finished.elapsed() >= section_fresh_for(candidate.own)
                });
                let mut shown = report.total;
                let mut withheld = report.hidden;
                section.ahead = ahead;
                section.changed_ms = entry.evidence.changed_ms();
                section.age_ms = held.map(|ready| ms(ready.finished.elapsed()));
                if !count_only {
                    if written.status() == Some(WrittenState::Ready) {
                        section.agent =
                            Some(written.count(&candidate.repo.root, &report.work_paths));
                    }
                    if held.is_some_and(|ready| ready.count_only) {
                        partial = true;
                    } else {
                        let cap = if candidate.own {
                            left
                        } else {
                            left.min(per_section)
                        };
                        if let Some(judged) = judge_rows(
                            report,
                            &candidate.repo.root,
                            policy,
                            cap,
                            deadline,
                            &written,
                        ) {
                            let files = file_rows_from(
                                judged.rows.into_iter(),
                                &candidate.repo.root,
                                cwd.as_deref(),
                                &table,
                                listing,
                                Some(&written),
                            );
                            left -= files.len();
                            shown = shown.saturating_sub(judged.hidden + judged.stale);
                            section.agent = section
                                .agent
                                .map(|agent| agent.saturating_sub(judged.rejected_written));
                            withheld += judged.hidden;
                            if judged.stale > 0 {
                                partial = true;
                                queue_listing(&candidate.repo, &table, shared, listing, false);
                            }
                            let cut = shown.saturating_sub(files.len());
                            section.cut = (cut > 0).then_some(cut);
                            section.files = Some(files);
                        } else {
                            partial = true;
                        }
                    }
                }
                total += shown;
                hidden += withheld;
                section.total = Some(shown);
                section.hidden = Some(withheld);
            }
            Some(Answer::GitFailed(_)) => section.reason = Some(ChangeListReason::GitFailed),
            // Its count is outstanding even when the read was stopped a
            // moment ago: the next request starts another.
            _ => {
                pending += 1;
                partial = true;
            }
        }
        grants.push(grant);
        sections.push(section);
    }
    table
        .checkouts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .grant(&grants);
    if !resolving {
        super::tree::remember_reach(
            &table,
            &snapshot,
            super::tree::ReachJudgment {
                source: super::tree::Judgment::Work,
                at: judged_at,
                named_at,
                reach: &reach,
                changed: relative_changed,
            },
            headers,
        );
    }
    partial |= pending > 0;
    let reason = reason
        .or_else(|| (sections.is_empty() && !partial).then_some(ChangeListReason::NoCheckout));
    let status = written.status();
    Some(PaneWork {
        folder: cwd
            .as_deref()
            .filter(|_| reach.own.is_none() && !blocked.iter().any(|row| row.own))
            .and_then(|path| super::tree::live::describe(path, policy)),
        blocked,
        named,
        sections: Some(sections),
        total: Some(total),
        hidden: Some(hidden),
        pending: Some(pending),
        more: Some(more),
        partial,
        age_ms: 0,
        took_ms: 0,
        retry_ms: (partial || status == Some(WrittenState::Reading)).then_some(RETRY_MS),
        reason,
        written: status.filter(|_| !count_only),
        outside: (!count_only).then(|| written.outside(&table)).flatten(),
    })
}

#[derive(Default)]
struct JudgedRows<'a> {
    rows: Vec<&'a super::checkout::Row>,
    hidden: usize,
    stale: usize,
    rejected_written: usize,
}

fn judge_rows<'a>(
    report: &'a super::checkout::Report,
    root: &Path,
    policy: &super::policy::Policy,
    cap: usize,
    deadline: Instant,
    written: &View,
) -> Option<JudgedRows<'a>> {
    let mut judged = JudgedRows {
        rows: Vec::with_capacity(cap.min(report.rows.len())),
        ..JudgedRows::default()
    };
    for row in &report.rows {
        if judged.rows.len() == cap {
            break;
        }
        if remaining(deadline) <= Duration::from_millis(5) {
            return None;
        }
        let path = root.join(&row.target.path);
        let submodule = row.target.kind == ChangeKind::Submodule;
        // Allow a directory through the permission check so a replaced file
        // can be distinguished from a location the hand-over rule hides.
        if !super::checkout::allowed(policy, &path, true)
            || row
                .target
                .from
                .as_ref()
                .is_some_and(|from| !super::checkout::allowed(policy, &root.join(from), submodule))
        {
            judged.hidden += 1;
        } else {
            match path.symlink_metadata() {
                Ok(metadata) if metadata.is_dir() && !submodule => judged.stale += 1,
                Ok(_) => {
                    judged.rows.push(row);
                    continue;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    if row.target.kind == ChangeKind::Deleted {
                        judged.rows.push(row);
                        continue;
                    }
                    judged.stale += 1;
                }
                Err(_) => judged.hidden += 1,
            }
        }
        judged.rejected_written += usize::from(written.contains(&path));
    }
    Some(judged)
}

pub(super) fn epoch_ms(time: SystemTime) -> Option<u64> {
    time.duration_since(UNIX_EPOCH).ok().map(ms)
}

pub(super) fn head_moved_ms(repo: &Repository) -> Option<u64> {
    // The per-worktree HEAD reflog records checkouts and ref updates,
    // including a detached HEAD and the original clone.
    let path = repo.git_dir.join("logs/HEAD");
    let mut log = crate::platform::named_file::open_read(&path).ok()?;
    let len = log.metadata().ok()?.len();
    log.seek(SeekFrom::Start(len.saturating_sub(64 * 1024)))
        .ok()?;
    let mut tail = Vec::new();
    (&mut log).take(64 * 1024).read_to_end(&mut tail).ok()?;
    let line = tail.trim_ascii_end().rsplit(|&ch| ch == b'\n').next()?;
    let identity = line.split(|&ch| ch == b'\t').next()?;
    let seconds = identity.rsplit(|&ch| ch == b' ').nth(1)?;
    std::str::from_utf8(seconds)
        .ok()?
        .parse::<u64>()
        .ok()?
        .checked_mul(1000)
}
