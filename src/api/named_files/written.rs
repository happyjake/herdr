mod audit;
mod follow;
mod parser;
#[cfg(all(test, unix))]
mod parser_tests;
mod records;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use super::changes::{checkouts::Walk, repository::Repository};
use super::policy::Policy;
use super::policy_cache::PolicySnapshot;
use super::{ListedFile, Listing, PaneFiles};
use crate::api::schema::{OutsideFile, OutsideFiles, WrittenState};
pub(super) use audit::Audit;
pub(super) use follow::{Cursor, Record};
pub(super) use parser::millis;
pub(crate) use records::Session;

const INTERVAL: Duration = Duration::from_secs(2);
const REPOSITORY_PATHS: usize = 256;
const OUTSIDE_LIMIT: usize = 100;

type Job = Box<dyn FnOnce() + Send>;

fn lane() -> Option<&'static mpsc::Sender<Job>> {
    static LANE: OnceLock<Option<mpsc::Sender<Job>>> = OnceLock::new();
    LANE.get_or_init(|| {
        let (send, receive) = mpsc::channel::<Job>();
        let receive = Arc::new(Mutex::new(receive));
        let mut started = false;
        for _ in 0..2 {
            let receive = receive.clone();
            started |= crate::thread_spawn::spawn_named(audit::WORKER, move || {
                crate::platform::lower_background_thread_priority();
                loop {
                    let next = receive
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .recv();
                    match next {
                        Ok(work) => {
                            let _ = catch_unwind(AssertUnwindSafe(work));
                        }
                        Err(_) => break,
                    }
                }
            })
            .is_ok();
        }
        started.then_some(send)
    })
    .as_ref()
}

#[derive(Default)]
pub(super) struct PaneWritten {
    generation: AtomicU64,
    state: Mutex<State>,
    outside: Mutex<FamilyOutside>,
    outside_watchers: Mutex<Vec<Weak<PaneFiles>>>,
    ids: Mutex<OutsideIds>,
}

impl fmt::Debug for PaneWritten {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PaneWritten").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct State {
    session: Option<Session>,
    hint_pending: bool,
    records: records::Records,
    held: Option<Arc<Reading>>,
    running: Option<u64>,
    finished: Option<Instant>,
    settled: bool,
}

impl State {
    fn fresh(&self) -> bool {
        self.finished.is_some_and(|at| at.elapsed() < INTERVAL)
    }
}

// Following the record belongs to the writer. Judging the paths it
// mentions depends on which pane is asking.
struct Reading {
    facts: Arc<records::ReadFacts>,
    views: Vec<Arc<Snapshot>>,
}

impl Reading {
    fn has_view(&self, listing: &Arc<Listing>) -> bool {
        let policy = listing.policy.get();
        self.views
            .iter()
            .any(|view| !view.incomplete && view.matches(listing, policy.as_deref()))
    }

    fn judge(
        facts: Arc<records::ReadFacts>,
        previous: Option<&Self>,
        listing: &Arc<Listing>,
        audit: &mut Audit,
        active: impl Fn() -> bool,
    ) -> (Self, bool) {
        let next = Snapshot::build(&facts, listing, audit, active);
        let mut views = Vec::new();
        if let Some(held) = previous.filter(|held| Arc::ptr_eq(&held.facts, &facts)) {
            // Keep other readers' judgments only for this same record read.
            views.extend(
                held.views
                    .iter()
                    .filter(|view| {
                        view.config.strong_count() > 0 && !view.config.ptr_eq(&next.config)
                    })
                    .cloned(),
            );
        }
        let same = previous.and_then(|held| held.views.iter().find(|view| view.equivalent(&next)));
        let changed = same.is_none();
        views.push(same.cloned().unwrap_or_else(|| Arc::new(next)));
        (Self { facts, views }, changed)
    }
}

struct ReadCompletion<'a> {
    owner: &'a Arc<PaneFiles>,
    generation: u64,
    reading: bool,
}

impl Drop for ReadCompletion<'_> {
    fn drop(&mut self) {
        let pane = &self.owner.written;
        let mut state = pane.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.running = None;
        if self.reading {
            state.finished = Some(Instant::now());
        }
        let abandoned = if std::thread::panicking()
            && pane.generation.load(Ordering::Acquire) == self.generation
        {
            state.settled = true;
            Some((state.held.take(), std::mem::take(&mut state.records)))
        } else {
            None
        };
        // A report can arrive after the worker's last check but before
        // it releases the pane's slot.
        if state.hint_pending {
            PaneWritten::queue(self.owner, &mut state, None);
        }
        drop(state);
        drop(abandoned);
    }
}

struct Snapshot {
    incomplete: bool,
    config: Weak<Listing>,
    policy: Option<Arc<PolicySnapshot>>,
    records: HashSet<PathBuf>,
    paths: HashSet<PathBuf>,
    repos: Vec<WrittenRepo>,
    outside: Vec<Outside>,
}

#[derive(Clone, PartialEq, Eq)]
pub(in crate::api::named_files) struct WrittenRepo {
    pub(in crate::api::named_files) repo: Repository,
    pub(in crate::api::named_files) ms: u64,
    pub(in crate::api::named_files) observed: Instant,
}

#[derive(Clone, PartialEq, Eq)]
struct Outside {
    file: ListedFile,
    name: String,
    path: String,
    ms: u64,
    size: u64,
}

impl PaneWritten {
    pub(super) fn sync(owner: &Arc<PaneFiles>, session: Option<Session>) {
        let pane = &owner.written;
        let mut state = pane.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.session == session {
            return;
        }
        if state
            .session
            .as_ref()
            .zip(session.as_ref())
            .is_some_and(|(previous, next)| previous.same_conversation(next))
        {
            state.session = session;
            if state.running.is_some() || state.finished.is_some() {
                state.hint_pending = true;
                // Recheck the selection during cooldown without opening a record.
                Self::queue(owner, &mut state, None);
            }
        } else {
            pane.generation.fetch_add(1, Ordering::Release);
            let old = std::mem::take(&mut *state);
            state.session = session;
            state.running = old.running;
            state.finished = old.finished;
            drop(state);
            if old.session.is_some() {
                if let Some(lane) = lane() {
                    let _ = lane.send(Box::new(move || drop(old)));
                }
            }
        }
    }

    fn kick(owner: &Arc<PaneFiles>, listing: &Arc<Listing>) {
        let pane = &owner.written;
        let mut state = pane.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.fresh()
            && state
                .held
                .as_ref()
                .is_none_or(|held| held.has_view(listing))
        {
            return;
        }
        Self::queue(owner, &mut state, Some(listing.clone()));
    }

    fn queue(owner: &Arc<PaneFiles>, state: &mut State, listing: Option<Arc<Listing>>) {
        if state.running.is_some() || state.session.is_none() || owner.is_retired() {
            return;
        }
        let Some(lane) = lane() else {
            state.settled = true;
            return;
        };
        let generation = owner.written.generation.load(Ordering::Acquire);
        let owner = Arc::downgrade(owner);
        state.running = lane
            .send(Box::new(move || {
                if let Some(owner) = owner.upgrade() {
                    Self::run(owner, listing, generation);
                }
            }))
            .is_ok()
            .then_some(generation);
        if state.running.is_none() {
            state.settled = true;
        }
    }

    fn run(owner: Arc<PaneFiles>, mut listing: Option<Arc<Listing>>, generation: u64) {
        let pane = &owner.written;
        let mut completion = ReadCompletion {
            owner: &owner,
            generation,
            reading: false,
        };
        let active =
            || !owner.is_retired() && pane.generation.load(Ordering::Acquire) == generation;
        let mut records = {
            let mut state = pane.state.lock().unwrap_or_else(PoisonError::into_inner);
            if !active() {
                return;
            }
            std::mem::take(&mut state.records)
        };
        let home = crate::worktree::home_dir().and_then(|home| home.canonicalize().ok());
        let home = home.as_deref();
        let mut selected = None;
        let mut result = None;
        loop {
            let mut state = pane.state.lock().unwrap_or_else(PoisonError::into_inner);
            if !active() {
                return;
            }
            let Some(session) = state.session.as_ref() else {
                return;
            };
            if selected.as_ref() != Some(session) {
                let session = session.clone();
                drop(state);
                let main = records.locate(&session, home);
                let missing = main.is_none();
                let mut state = pane.state.lock().unwrap_or_else(PoisonError::into_inner);
                if !active() {
                    return;
                }
                if state.session.as_ref() != Some(&session) {
                    continue;
                }
                let old_records = records.select(&session, main);
                let previous = old_records.is_some().then(|| {
                    state.settled = missing;
                    (state.held.take(), result.take())
                });
                selected = Some(session);
                drop(state);
                drop((old_records, previous));
                continue;
            }
            let read = listing.take().map(|listing| (listing, session.clone()));
            state.hint_pending = false;
            if let Some((listing, session)) = read {
                let previous = state.held.clone();
                let cached = previous
                    .as_ref()
                    .filter(|_| state.fresh())
                    .map(|held| held.facts.clone());
                drop(state);
                let mut audit = Audit::new(home);
                let start = Instant::now();
                let facts = if let Some(facts) = cached {
                    Some(facts)
                } else {
                    completion.reading = true;
                    match records.read(&session, home, &mut audit, active) {
                        Ok(Some(facts)) if active() => Some(Arc::new(facts)),
                        Err(_) => {
                            records = records::Records::default();
                            None
                        }
                        _ => None,
                    }
                };
                let (held, changed) = match facts {
                    Some(facts) => {
                        let (reading, changed) = Reading::judge(
                            facts,
                            previous.as_deref(),
                            &listing,
                            &mut audit,
                            active,
                        );
                        (Some(Arc::new(reading)), changed)
                    }
                    None => (None, previous.is_some()),
                };
                if completion.reading {
                    audit.finish(start);
                }
                result = Some((held, changed));
                // Accept the read only after checking the latest report again.
                continue;
            }
            state.records = records;
            if let Some((held, changed)) = result {
                state.settled = true;
                let old = std::mem::replace(&mut state.held, held);
                drop(state);
                drop(old);
                if changed {
                    let watchers = pane
                        .outside_watchers
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone();
                    for watcher in watchers.into_iter().filter_map(|watcher| watcher.upgrade()) {
                        watcher.written.refresh_outside();
                    }
                }
            }
            return;
        }
    }

    fn contains(&self, path: &Path) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .held
            .as_ref()
            .is_some_and(|held| {
                held.views
                    .iter()
                    .any(|snapshot| snapshot.paths.contains(path))
            })
    }

    pub(super) fn open(&self, id: &str) -> Option<ListedFile> {
        let ids = self.ids.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = ids.by_id.get(id)?;
        entry
            .sources
            .iter()
            .any(|owner| {
                owner.upgrade().is_some_and(|owner| {
                    !owner.is_retired() && owner.written.contains(&entry.file.canonical)
                })
            })
            .then(|| entry.file.clone())
    }

    fn refresh_outside(&self) {
        let (family, listing, version) = {
            let mut state = self.outside.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(listing) = state.listing.upgrade() else {
                return;
            };
            state.version += 1;
            (state.family.clone(), listing, state.version)
        };
        let view = family.view(&listing);
        let next = Arc::new(OutsideSummary::build(&view.held));
        let mut state = self.outside.lock().unwrap_or_else(PoisonError::into_inner);
        if state.version == version {
            state.held = Some(next);
        }
    }
}

impl Snapshot {
    fn matches(&self, listing: &Arc<Listing>, policy: Option<&PolicySnapshot>) -> bool {
        self.config.ptr_eq(&Arc::downgrade(listing))
            && self.policy_generation() == policy.map(|snapshot| snapshot.generation)
    }

    fn equivalent(&self, other: &Self) -> bool {
        self.incomplete == other.incomplete
            && self.config.ptr_eq(&other.config)
            && self.policy_generation() == other.policy_generation()
            && self.records == other.records
            && self.paths == other.paths
            && self.repos == other.repos
            && self.outside == other.outside
    }

    fn policy_generation(&self) -> Option<u64> {
        self.policy.as_ref().map(|policy| policy.generation)
    }

    fn build(
        facts: &records::ReadFacts,
        listing: &Arc<Listing>,
        audit: &mut Audit,
        active: impl Fn() -> bool,
    ) -> Self {
        let snapshot = listing.policy.get();
        let policy = snapshot.as_ref().map(|snapshot| &snapshot.policy);
        let mut paths = HashSet::new();
        let mut outside = HashMap::<PathBuf, Outside>::new();
        let mut repos = HashMap::<PathBuf, WrittenRepo>::new();
        let mut walk = policy.map(Walk::new);
        let checks = super::changes::repository::Checks::until(Instant::now() + INTERVAL);
        for (index, (path, fact)) in facts.writes.iter().enumerate() {
            if !active() {
                break;
            }
            paths.insert(path.clone());
            let (Some(walk), Some(policy)) = (&mut walk, policy) else {
                continue;
            };
            audit.inspect();
            let Ok(judged) = policy.judge_listing(path) else {
                continue;
            };
            // A missing written path can still name a change in its checkout.
            let missing;
            let place = if let Some(file) = &judged {
                file.canonical.as_path()
            } else if path.components().any(|part| part == Component::ParentDir) {
                let Some(canonical) = policy.canonical_missing_file(path) else {
                    continue;
                };
                missing = canonical;
                missing.as_path()
            } else {
                path.as_path()
            };
            if place != path.as_path() {
                paths.insert(place.to_owned());
            }
            let Some(folder) = place.parent() else {
                continue;
            };
            if let Some(root) = walk.root_of(folder) {
                if index < REPOSITORY_PATHS {
                    if let Some(repo) = walk.repository(&root) {
                        repos
                            .entry(root)
                            .and_modify(|held| {
                                held.observed = held.observed.max(fact.observed);
                            })
                            .or_insert(WrittenRepo {
                                repo,
                                ms: fact.ms,
                                observed: fact.observed,
                            });
                    }
                }
            } else if let Some(file) = judged {
                let Some(name) = file.canonical.file_name() else {
                    continue;
                };
                let name = name.to_string_lossy().into_owned();
                outside
                    .entry(file.canonical.clone())
                    .or_insert_with(|| Outside {
                        name,
                        path: policy.display_path(&file.canonical),
                        ms: fact.ms,
                        size: file.facts.size,
                        file: ListedFile {
                            canonical: file.canonical,
                            spelling: path.clone(),
                        },
                    });
            }
        }
        let mut repos: Vec<_> = repos.into_values().collect();
        repos.sort_unstable_by(|a, b| (b.ms, &b.repo.root).cmp(&(a.ms, &a.repo.root)));
        let mut outside: Vec<_> = outside.into_values().collect();
        sort_outside(&mut outside);
        Self {
            incomplete: checks.incomplete(),
            records: facts.paths.iter().cloned().collect(),
            paths,
            repos,
            outside,
            config: Arc::downgrade(listing),
            policy: snapshot,
        }
    }
}

fn sort_outside(rows: &mut [Outside]) {
    rows.sort_unstable_by(outside_order);
}

fn outside_order(a: &Outside, b: &Outside) -> std::cmp::Ordering {
    (b.ms, &a.file.canonical).cmp(&(a.ms, &b.file.canonical))
}

#[derive(Debug, Default, Clone)]
pub(crate) struct Family(Vec<Weak<PaneFiles>>);

impl Family {
    pub(crate) fn new<'a>(
        members: impl IntoIterator<Item = (&'a Arc<PaneFiles>, Option<Session>)>,
    ) -> Self {
        let mut panes = Vec::new();
        for (pane, session) in members {
            let has_session = session.is_some();
            PaneWritten::sync(pane, session);
            if has_session {
                panes.push(Arc::downgrade(pane));
            }
        }
        Self(panes)
    }

    pub(super) fn kick(&self, listing: &Arc<Listing>) {
        if cfg!(unix) {
            for pane in self.0.iter().filter_map(Weak::upgrade) {
                PaneWritten::kick(&pane, listing);
            }
        }
    }

    pub(super) fn watch_outside(&self, owner: &Arc<PaneFiles>, listing: &Arc<Listing>) {
        let owner_weak = Arc::downgrade(owner);
        let listing = Arc::downgrade(listing);
        {
            let mut state = owner
                .written
                .outside
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if state.family.same_members(self) && state.listing.ptr_eq(&listing) {
                return;
            }
            state.family = self.clone();
            state.listing = listing;
            state.version += 1;
        }
        if self.0.len() < 2 {
            return;
        }
        for member in self.0.iter().filter_map(Weak::upgrade) {
            let mut watchers = member
                .written
                .outside_watchers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            watchers.retain(|watcher| watcher.strong_count() > 0);
            if !watchers.iter().any(|watcher| watcher.ptr_eq(&owner_weak)) {
                watchers.push(owner_weak.clone());
            }
        }
    }

    fn same_members(&self, other: &Self) -> bool {
        self.0.len() == other.0.len() && self.0.iter().zip(&other.0).all(|(a, b)| a.ptr_eq(b))
    }

    pub(super) fn view(&self, listing: &Arc<Listing>) -> View {
        let policy = listing.policy.get();
        self.snapshot(|held| held.matches(listing, policy.as_deref()))
    }

    pub(super) fn view_for_policy(&self, policy: &Policy) -> View {
        self.snapshot(|held| {
            held.policy
                .as_ref()
                .is_some_and(|held| &held.policy == policy)
        })
    }

    fn snapshot(&self, valid: impl Fn(&Snapshot) -> bool) -> View {
        let mut view = View::default();
        for owner in &self.0 {
            let Some(pane) = owner.upgrade().filter(|pane| !pane.is_retired()) else {
                continue;
            };
            let state = pane
                .written
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !state.settled && state.session.is_some() {
                view.reading = true;
            }
            if let Some(held) = &state.held {
                if let Some(snapshot) = held.views.iter().find(|snapshot| valid(snapshot)) {
                    view.incomplete |= snapshot.incomplete;
                    view.held.push((owner.clone(), snapshot.clone()));
                } else {
                    view.reading = true;
                    view.pending_records.push(held.facts.clone());
                }
            }
        }
        view
    }
}

#[derive(Default)]
pub(super) struct View {
    pub(super) incomplete: bool,
    held: Vec<(Weak<PaneFiles>, Arc<Snapshot>)>,
    reading: bool,
    pending_records: Vec<Arc<records::ReadFacts>>,
}

impl View {
    pub(super) fn status(&self) -> Option<WrittenState> {
        cfg!(unix).then_some(if self.reading || self.incomplete {
            WrittenState::Reading
        } else if !self.held.is_empty() {
            WrittenState::Ready
        } else {
            WrittenState::None
        })
    }

    pub(super) fn contains(&self, path: &Path) -> bool {
        self.held.iter().any(|(_, held)| held.paths.contains(path))
    }

    pub(super) fn record(&self, path: &Path) -> bool {
        self.held
            .iter()
            .any(|(_, held)| held.records.contains(path))
            || self
                .pending_records
                .iter()
                .any(|facts| facts.paths.iter().any(|record| record == path))
    }

    pub(super) fn count(&self, root: &Path, paths: &[PathBuf]) -> usize {
        if self.held.is_empty() {
            return 0;
        }
        paths
            .iter()
            .filter(|path| self.contains(&root.join(path)))
            .count()
    }

    pub(super) fn matches(&self, root: &Path, paths: &[PathBuf]) -> bool {
        !self.held.is_empty() && paths.iter().any(|path| self.contains(&root.join(path)))
    }

    pub(super) fn repos(&self) -> Vec<WrittenRepo> {
        let mut repos = HashMap::<&Path, WrittenRepo>::new();
        for (_, held) in &self.held {
            for candidate in &held.repos {
                repos
                    .entry(&candidate.repo.root)
                    .and_modify(|kept| {
                        kept.ms = kept.ms.max(candidate.ms);
                        kept.observed = kept.observed.max(candidate.observed);
                    })
                    .or_insert_with(|| candidate.clone());
            }
        }
        let mut repos: Vec<_> = repos.into_values().collect();
        repos.sort_unstable_by(|a, b| (b.ms, &b.repo.root).cmp(&(a.ms, &a.repo.root)));
        repos
    }

    pub(super) fn outside(&self, owner: &Arc<PaneFiles>) -> Option<OutsideFiles> {
        if self.status() != Some(WrittenState::Ready) {
            return None;
        }
        let cached;
        let (items, total) = match self.held.as_slice() {
            [] => return None,
            [(_, held)] => (&held.outside[..], held.outside.len()),
            _ => {
                cached = self.family_outside(owner);
                (&cached.rows[..], cached.total)
            }
        };
        let mut ids = owner
            .written
            .ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let files: Vec<_> = items
            .iter()
            .take(OUTSIDE_LIMIT)
            .filter_map(|item| {
                let writers = self
                    .held
                    .iter()
                    .filter(|(_, held)| held.paths.contains(&item.file.canonical))
                    .map(|(owner, _)| owner.clone())
                    .collect();
                let id = ids.remember(&item.file, writers)?;
                Some(OutsideFile {
                    id,
                    name: item.name.clone(),
                    path: item.path.clone(),
                    written_ms: item.ms,
                    size: item.size,
                })
            })
            .collect();
        let cut = total.saturating_sub(files.len());
        (!files.is_empty()).then_some(OutsideFiles {
            total,
            files,
            cut: (cut > 0).then_some(cut),
        })
    }

    fn family_outside(&self, owner: &Arc<PaneFiles>) -> Arc<OutsideSummary> {
        let summary = &owner.written.outside;
        let version = {
            let state = summary.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(held) = state.held.as_ref().filter(|held| held.matches(self)) {
                return held.clone();
            }
            state.version
        };
        // A change in the family can precede the next reader job.
        // Its held rows already contain every fact needed for this merge.
        let next = Arc::new(OutsideSummary::build(&self.held));
        let mut state = summary.lock().unwrap_or_else(PoisonError::into_inner);
        if state.version == version {
            state.held = Some(next.clone());
        }
        next
    }
}

#[derive(Default)]
struct FamilyOutside {
    held: Option<Arc<OutsideSummary>>,
    family: Family,
    listing: Weak<Listing>,
    version: u64,
}

struct OutsideSummary {
    inputs: Vec<Weak<Snapshot>>,
    rows: Vec<Outside>,
    total: usize,
}

impl OutsideSummary {
    fn build(inputs: &[(Weak<PaneFiles>, Arc<Snapshot>)]) -> Self {
        let mut rows = HashMap::<&Path, &Outside>::new();
        for (_, held) in inputs {
            for item in &held.outside {
                rows.entry(&item.file.canonical)
                    .and_modify(|kept| {
                        if kept.ms < item.ms {
                            *kept = item;
                        }
                    })
                    .or_insert(item);
            }
        }
        let total = rows.len();
        let mut rows: Vec<_> = rows.into_values().collect();
        if rows.len() > OUTSIDE_LIMIT {
            rows.select_nth_unstable_by(OUTSIDE_LIMIT, |a, b| outside_order(a, b));
            rows.truncate(OUTSIDE_LIMIT);
        }
        rows.sort_unstable_by(|a, b| outside_order(a, b));
        Self {
            inputs: inputs
                .iter()
                .map(|(_, held)| Arc::downgrade(held))
                .collect(),
            rows: rows.into_iter().cloned().collect(),
            total,
        }
    }

    fn matches(&self, view: &View) -> bool {
        self.inputs.len() == view.held.len()
            && self
                .inputs
                .iter()
                .zip(&view.held)
                .all(|(input, (_, held))| input.ptr_eq(&Arc::downgrade(held)))
    }
}

#[derive(Default)]
struct OutsideIds {
    by_id: HashMap<String, OutsideEntry>,
    by_path: HashMap<PathBuf, String>,
    oldest: BTreeMap<u64, String>,
    seq: u64,
}

struct OutsideEntry {
    file: ListedFile,
    sources: Vec<Weak<PaneFiles>>,
    seq: u64,
}

impl OutsideIds {
    fn remember(&mut self, file: &ListedFile, sources: Vec<Weak<PaneFiles>>) -> Option<String> {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        let id = if let Some(id) = self.by_path.get(&file.canonical) {
            let id = id.clone();
            if let Some(entry) = self.by_id.get(&id) {
                self.oldest.remove(&entry.seq);
            }
            id
        } else {
            let id = loop {
                let mut bytes = [0; 16];
                getrandom::fill(&mut bytes).ok()?;
                let id = format!("w_{}", URL_SAFE_NO_PAD.encode(bytes));
                if !self.by_id.contains_key(&id) {
                    break id;
                }
            };
            self.by_path.insert(file.canonical.clone(), id.clone());
            id
        };
        self.seq += 1;
        self.oldest.insert(self.seq, id.clone());
        self.by_id.insert(
            id.clone(),
            OutsideEntry {
                file: file.clone(),
                sources,
                seq: self.seq,
            },
        );
        if self.by_id.len() > super::MAX_PANE_FILES {
            if let Some((_, oldest)) = self.oldest.pop_first() {
                if let Some(entry) = self.by_id.remove(&oldest) {
                    self.by_path.remove(&entry.file.canonical);
                }
            }
        }
        Some(id)
    }
}
