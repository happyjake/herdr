mod checkout;
pub(super) mod checkouts;
mod commit_files;
mod commits;
mod git_lane;
mod issue_tracker;
mod named_commits;
mod past;
pub(super) mod repository;
mod search;
mod tree;
mod work;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use sha2::{Digest, Sha256};

use crate::api::{
    schema::{
        ChangeHunksResult, ChangeListReason, ChangeOpenResult, ChangedFile, Method, PaneChange,
        PaneChangeHunks, PaneChangeHunksParams, PaneChangeList, PaneChangeOpenParams,
        PaneChangesParams, Request, ResponseResult, SuccessResponse, WrittenState,
    },
    server::error_response_json,
    ApiRequestSender,
};
use crate::pane::PaneProcessProbe;

use super::written::View;
use super::{open::OpenState, policy, ListedFile, Listing, PaneFiles, SharedNamedFiles};
use checkout::{ms, Answer, Query, Work};
pub(in crate::api) use checkouts::handle_checkouts;
pub(in crate::api::named_files) use checkouts::{CountFill, Grants};
pub(in crate::api) use commit_files::handle_commit_files;
pub(super) use commit_files::handle_links as handle_commit_links;
pub(super) use commit_files::CommitFileTable;
pub(in crate::api) use commit_files::{
    handle_chunk as handle_commit_chunk, handle_open as handle_commit_open, is_commit_file,
    unsupported as unsupported_commit_file,
};
pub(in crate::api::named_files) use commits::CommitTable;
pub(in crate::api) use commits::{handle_commit_card, handle_commits};
pub(super) use git_lane::{Lane, PaneResolvers};
pub(in crate::api) use named_commits::handle_named_commits;
pub(super) use named_commits::{commit_marks, NamedCommits};
pub(in crate::api) use past::{handle_commit_change, handle_file_history, handle_line_change};
use repository::{DiscoveryError, Repository};
pub(in crate::api) use search::work::handle_work_search;
pub(super) use search::work::Question as SearchQuestion;
pub(in crate::api) use search::{handle_name_find, handle_related, handle_search};
pub(in crate::api) use tree::handle_tree;
pub(super) use tree::{
    flat_file_allowed, live::admits_folder, outside_repositories, FlatRoot, TreeState,
};
pub(in crate::api) use work::handle_work;
pub(super) use work::NamedDiscovery;

pub(super) const HOLD: Duration = Duration::from_millis(250);
const RETRY_MS: u64 = 500;

#[derive(Clone, Debug, Default)]
pub(crate) struct PaneChangesCapture(Arc<OnceLock<Context>>, Option<super::LookupAudit>);

#[derive(Debug, Clone)]
pub(super) struct Context {
    pub(super) reach: super::PaneReach,
    table: Weak<PaneFiles>,
    written: super::WrittenFamily,
}

#[derive(Debug, Clone)]
pub(crate) struct FamilyPane {
    pub(crate) id: crate::layout::PaneId,
    pub(crate) pane: crate::api::schema::WorkPane,
    pub(crate) probe: Option<PaneProcessProbe>,
    pub(crate) cwd: PathBuf,
    pub(crate) live: Arc<OnceLock<Option<PathBuf>>>,
    pub(crate) order: u32,
}

impl FamilyPane {
    pub(super) fn live_folder(&self) -> Option<&Path> {
        self.live
            .get_or_init(|| self.probe.as_ref()?.working_folder()?.canonicalize().ok())
            .as_deref()
    }

    fn working_folder(&self) -> Option<PathBuf> {
        // An initialized miss includes a folder omitted at the deadline.
        // Never probe its mount again from a checkout resolver.
        if let Some(folder) = self.live.get() {
            return folder.clone();
        }
        self.live_folder()
            .map(Path::to_owned)
            .or_else(|| self.cwd.canonicalize().ok())
    }
}

pub(super) fn read_issue_base(
    shared: &SharedNamedFiles,
    listing: &Arc<Listing>,
    context: &super::ReadContext,
) -> Option<String> {
    let table = context.table.upgrade()?;
    if table.is_retired() {
        return None;
    }
    let cwd = context.reach.canonical_folder()?;
    let issue_base = shared.changes.trackers.lookup(listing, cwd, false).cached();
    if listing.current_under(&shared.current()) {
        issue_base
    } else {
        None
    }
}

pub(super) fn wait_for_issue_base(
    shared: &SharedNamedFiles,
    listing: &Arc<Listing>,
    table: &PaneFiles,
    folder: &Path,
) -> Option<String> {
    if table.is_retired() || !listing.current_under(&shared.current()) {
        return None;
    }
    let base = shared
        .changes
        .trackers
        .lookup(listing, folder, true)
        .wait(listing)?;
    (!table.is_retired() && listing.current_under(&shared.current())).then_some(base)
}

impl Context {
    pub(super) fn for_file(reach: super::PaneReach, table: Weak<PaneFiles>) -> Self {
        Self {
            reach,
            table,
            written: Default::default(),
        }
    }
    pub(super) fn listing(&self, base: &Arc<Listing>) -> Arc<Listing> {
        self.table
            .upgrade()
            .map_or_else(|| base.clone(), |table| self.reach.listing(base, &table))
    }

    pub(super) fn external_file_listing(&self, base: &Arc<Listing>) -> Option<Arc<Listing>> {
        self.reach
            .external_file_listing(base, self.table.upgrade()?.as_ref())
    }

    /// The pane's working folder, canonical.
    fn working_folder(&self) -> Option<PathBuf> {
        self.reach.canonical_folder().map(Path::to_owned)
    }

    fn is_own_checkout(&self, repo: &Repository, policy: &policy::Policy) -> bool {
        self.working_folder()
            .and_then(|cwd| Repository::discover(&cwd, policy).ok())
            .as_ref()
            == Some(repo)
    }
}

/// The checkout a request is about: the one `checkout_id` names when given,
/// which must be one this pane was given and still reaches, else the one
/// that holds the pane's working folder.
fn chosen_checkout(
    context: &Context,
    table: &PaneFiles,
    checkout: Option<&str>,
    policy: &policy::Policy,
) -> Result<(Repository, PathBuf), PrepareError> {
    let cwd = context.working_folder();
    if let Some(checkout) = checkout {
        let repo = checkouts::granted(table, context, cwd.as_deref(), checkout, policy)
            .ok_or(PrepareError::Error("checkout_unknown"))?;
        let cwd = cwd.unwrap_or_else(|| repo.root.clone());
        return Ok((repo, cwd));
    }
    let cwd = cwd.ok_or(PrepareError::NoCheckout(ChangeListReason::NoCheckout))?;
    let repo = Repository::discover(&cwd, policy).map_err(|error| match error {
        DiscoveryError::Missing => PrepareError::NoCheckout(ChangeListReason::NoCheckout),
        DiscoveryError::Invalid => PrepareError::NoCheckout(ChangeListReason::GitFailed),
        DiscoveryError::Changing => PrepareError::Pending,
        DiscoveryError::Refused => PrepareError::RepositoryRefused,
    })?;
    Ok((repo, cwd))
}

impl PartialEq for PaneChangesCapture {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PaneChangesCapture {}

impl PaneChangesCapture {
    pub(crate) fn record(
        &self,
        reach: super::PaneReach,
        table: &Arc<PaneFiles>,
        written: super::WrittenFamily,
    ) {
        if let Some(audit) = &self.1 {
            audit.confirm(!table.private);
        }
        let _ = self.0.set(Context {
            reach,
            table: Arc::downgrade(table),
            written,
        });
    }
}

#[derive(Clone, Debug)]
struct ChangedPath {
    checkout: PathBuf,
    path: PathBuf,
    spelling: Option<PathBuf>,
}

type ChangedKey = (PathBuf, PathBuf, bool, Option<PathBuf>);

impl ChangedPath {
    fn listed(&self) -> ListedFile {
        let canonical = self.checkout.join(&self.path);
        ListedFile {
            spelling: self.spelling.clone().unwrap_or_else(|| canonical.clone()),
            canonical,
        }
    }

    fn key(&self, folder: bool) -> ChangedKey {
        (
            self.checkout.clone(),
            self.path.clone(),
            folder,
            folder.then(|| self.spelling.clone()).flatten(),
        )
    }
}

#[derive(Debug, Default)]
pub(super) struct IdTable {
    ids: HashMap<String, IdEntry>,
    paths: HashMap<ChangedKey, String>,
    oldest: BTreeMap<u64, String>,
    sequence: u64,
}

#[derive(Debug)]
struct IdEntry {
    path: ChangedPath,
    used: u64,
    folder: bool,
    disk_folder: bool,
}

impl IdTable {
    fn refresh(&mut self, id: &str) -> Option<&mut IdEntry> {
        let entry = self.ids.get_mut(id)?;
        self.oldest.remove(&entry.used);
        self.sequence += 1;
        entry.used = self.sequence;
        self.oldest.insert(entry.used, id.to_owned());
        Some(entry)
    }

    fn lookup(&mut self, id: &str) -> Option<ChangedPath> {
        self.refresh(id)
            .filter(|entry| !entry.folder)
            .map(|entry| entry.path.clone())
    }

    fn folder(&mut self, id: &str) -> Option<(ChangedPath, bool)> {
        self.refresh(id)
            .filter(|entry| entry.folder)
            .map(|entry| (entry.path.clone(), entry.disk_folder))
    }

    pub(super) fn named_file(&mut self, id: &str) -> Option<ListedFile> {
        Some(self.lookup(id)?.listed())
    }

    fn remember(&mut self, path: ChangedPath) -> Option<String> {
        self.remember_kind(path, false, false)
    }

    fn remember_kind(
        &mut self,
        path: ChangedPath,
        folder: bool,
        disk_folder: bool,
    ) -> Option<String> {
        let key = path.key(folder);
        if let Some(id) = self.paths.get(&key).cloned() {
            if let Some(entry) = self.refresh(&id) {
                entry.disk_folder = disk_folder;
                // An independently issued file id may also use the ordinary
                // checkout spelling. Opening an alias cannot grant that route.
                if entry.path.spelling.is_some() {
                    entry.path.spelling = path.spelling;
                }
                return Some(id);
            }
        }
        let id = loop {
            let mut bytes = [0; 16];
            getrandom::fill(&mut bytes).ok()?;
            let prefix = if folder { "d" } else { "g" };
            let id = format!("{prefix}_{}", URL_SAFE_NO_PAD.encode(bytes));
            if !self.ids.contains_key(&id) {
                break id;
            }
        };
        self.sequence += 1;
        self.ids.insert(
            id.clone(),
            IdEntry {
                path,
                used: self.sequence,
                folder,
                disk_folder,
            },
        );
        self.paths.insert(key, id.clone());
        self.oldest.insert(self.sequence, id.clone());
        Some(id)
    }

    fn evict_oldest_except<'a>(&mut self, published: impl Iterator<Item = &'a str>) {
        let excess = self.ids.len().saturating_sub(super::MAX_PANE_FILES);
        if excess == 0 {
            return;
        }
        let published: HashSet<_> = published.collect();
        let evicted: Vec<_> = self
            .oldest
            .iter()
            .filter(|(_, id)| !published.contains(id.as_str()))
            .take(excess)
            .map(|(&used, _)| used)
            .collect();
        for used in evicted {
            if let Some(entry) = self
                .oldest
                .remove(&used)
                .and_then(|id| self.ids.remove(&id))
            {
                self.paths.remove(&entry.path.key(entry.folder));
            }
        }
    }
}

pub(in crate::api) fn handle_changes(
    id: String,
    params: PaneChangesParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    let count_only = params.count_only;
    handle(
        id,
        params.pane_id,
        QueryParams::List {
            count_only,
            checkout: params.checkout_id,
        },
        api_tx,
        shared,
    )
}

pub(in crate::api) fn handle_change_open(
    id: String,
    params: PaneChangeOpenParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    if commit_files::is_commit_file(&params.id) {
        return commit_files::handle_diff(id, params.pane_id, params.id, false, api_tx, shared);
    }
    handle(
        id,
        params.pane_id,
        QueryParams::Open(params.id),
        api_tx,
        shared,
    )
}

pub(in crate::api) fn handle_change_hunks(
    id: String,
    params: PaneChangeHunksParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    if commit_files::is_commit_file(&params.id) {
        return commit_files::handle_diff(id, params.pane_id, params.id, true, api_tx, shared);
    }
    handle(
        id,
        params.pane_id,
        QueryParams::Hunks(params.id),
        api_tx,
        shared,
    )
}

#[derive(Clone)]
enum QueryParams {
    List {
        count_only: bool,
        checkout: Option<String>,
    },
    Open(String),
    Hunks(String),
}

enum PrepareError {
    NoCheckout(ChangeListReason),
    RepositoryRefused,
    Api(String),
    Error(&'static str),
    Pending,
}

struct Prepared {
    root: PathBuf,
    cwd: PathBuf,
    table: Arc<PaneFiles>,
    submission: git_lane::Submission,
    grant: Option<checkouts::Grant>,
    own: bool,
}

fn handle(
    id: String,
    pane_id: String,
    params: QueryParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    let deadline = Instant::now() + HOLD - Duration::from_millis(20);
    let listing = shared.current();
    if !listing.config.enabled {
        return failure(id, "named_files_off");
    }
    let lane = shared.changes.clone();
    let resolve = shared
        .changes
        .pane_request(&id, &pane_id, api_tx, &listing, deadline);
    let request_params = params.clone();
    let access = shared.access.clone();
    let written = Arc::new(OnceLock::new());
    let capture = written.clone();
    let Some(receiver) = resolve.resolve(move |context, policy| {
        if matches!(request_params, QueryParams::List { .. }) {
            if let Some(owner) = context.table.upgrade() {
                context.written.watch_outside(&owner, &policy);
            }
            context.written.kick(&policy);
            let _ = capture.set(context.written.clone());
        }
        prepare(lane, context, request_params, policy.clone(), access)
            .map(|prepared| (policy, prepared))
    }) else {
        return failure(id, "changes_busy");
    };
    let (
        listing,
        Prepared {
            root,
            cwd,
            table,
            submission,
            grant,
            own,
        },
    ) = match receiver.recv_timeout(remaining(deadline)) {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(PrepareError::NoCheckout(reason))) => {
            return no_checkout(
                id,
                &params,
                reason,
                written.get().map(|family| family.view(&listing)).as_ref(),
            )
        }
        Ok(Err(PrepareError::RepositoryRefused)) => {
            return repository_refused(
                id,
                &params,
                written.get().map(|family| family.view(&listing)).as_ref(),
            )
        }
        Ok(Err(PrepareError::Api(response))) => return response,
        Ok(Err(PrepareError::Error(code))) => return failure(id, code),
        Ok(Err(PrepareError::Pending)) | Err(_) => {
            return pending(
                id,
                params,
                written.get().map(|family| family.view(&listing)).as_ref(),
            )
        }
    };
    let cached = submission.kept.is_some();
    let refreshing = cached && submission.flight.is_some();
    let joined_at = submission
        .flight
        .as_ref()
        .filter(|_| submission.joined && matches!(params, QueryParams::List { .. }))
        .map(|flight| flight.started);
    let answer = submission
        .kept
        .or_else(|| submission.flight?.wait(remaining(deadline)));
    if table.is_retired() {
        return failure(id, "pane_not_found");
    }
    let current = shared.current();
    if !current.config.enabled {
        return failure(id, "named_files_off");
    }
    if !listing.current_under(&current) {
        return pending(id, params, None);
    }
    let written = written.get().map(|family| family.view(&listing));
    if let (QueryParams::Hunks(_), Some(ready)) = (&params, &answer) {
        shared.changes.discard_hunks_answer(&root, ready);
    }
    let age = answer.as_ref().and_then(|ready| {
        if cached {
            Some(ms(ready.finished.elapsed()))
        } else {
            joined_at.map(|started| ms(started.elapsed()))
        }
    });
    if let (Some(Answer::Listed(report)), Some(policy), Some(grant)) = (
        answer.as_ref().map(|ready| ready.answer.as_ref()),
        listing.policy.get(),
        grant.as_ref(),
    ) {
        table.tree.remember_checkout(
            policy.generation,
            deadline - HOLD,
            grant,
            &report.checkout,
            own,
            None,
        );
    }
    match (answer.as_ref().map(|ready| &*ready.answer), params) {
        (Some(Answer::Listed(report)), QueryParams::List { count_only, .. }) => {
            let marks = written.as_ref().filter(|_| !count_only);
            let agent = marks
                .filter(|view| view.status() == Some(WrittenState::Ready))
                .map(|view| view.count(&root, &report.work_paths));
            list_reply(
                id,
                PaneChangeList {
                    checkout: Some(report.checkout.clone()),
                    files: (!count_only).then(|| {
                        file_rows_from(
                            report.rows.iter(),
                            &root,
                            Some(&cwd),
                            &table,
                            &listing,
                            marks,
                        )
                    }),
                    total: report.total,
                    hidden: report.hidden,
                    partial: false,
                    age_ms: age.unwrap_or_default(),
                    took_ms: report.took_ms,
                    retry_ms: refreshing.then_some(RETRY_MS),
                    reason: None,
                    written: None,
                    agent,
                },
                marks,
            )
        }
        (Some(Answer::Opened { result, .. }), QueryParams::Open(change_id)) => {
            let mut result = (**result).clone();
            if let ChangeOpenResult::Ready {
                age_ms, retry_ms, ..
            } = &mut result
            {
                *age_ms = age;
                *retry_ms = refreshing.then_some(RETRY_MS);
            }
            reply(
                id,
                ResponseResult::PaneChange(PaneChange {
                    id: change_id,
                    result,
                }),
            )
        }
        (Some(Answer::Marked { result, .. }), QueryParams::Hunks(change_id)) => reply(
            id,
            ResponseResult::PaneChangeHunks(PaneChangeHunks {
                id: change_id,
                result: ChangeHunksResult::Ready(result.clone()),
            }),
        ),
        (Some(Answer::GitFailed(took)), QueryParams::List { count_only, .. }) => {
            let mut list = empty(count_only);
            list.took_ms = *took;
            list.reason = Some(ChangeListReason::GitFailed);
            list_reply(id, list, written.as_ref().filter(|_| !count_only))
        }
        (Some(Answer::Refused), QueryParams::Open(_) | QueryParams::Hunks(_)) => {
            failure(id, "change_refused")
        }
        (Some(Answer::RepositoryRefused), params) => {
            repository_refused(id, &params, written.as_ref())
        }
        (
            Some(Answer::Gone | Answer::ChangeGone { .. }),
            QueryParams::Open(_) | QueryParams::Hunks(_),
        ) => failure(id, "change_gone"),
        (Some(Answer::GitFailed(_)), QueryParams::Open(_) | QueryParams::Hunks(_)) => {
            failure(id, "git_failed")
        }
        (_, params) => pending(id, params, written.as_ref()),
    }
}

fn lookup_pane(
    id: String,
    pane_id: String,
    api_tx: &ApiRequestSender,
) -> Result<Context, PrepareError> {
    lookup_pane_with_audit(id, pane_id, api_tx, None)
}

fn lookup_pane_with_audit(
    id: String,
    pane_id: String,
    api_tx: &ApiRequestSender,
    audit: Option<super::LookupAudit>,
) -> Result<Context, PrepareError> {
    let capture = PaneChangesCapture(Default::default(), audit);
    let (respond_to, receive) = std::sync::mpsc::channel();
    api_tx
        .dispatch(
            Request {
                id,
                method: Method::InternalPaneChanges {
                    pane_id,
                    capture: capture.clone(),
                },
            },
            respond_to,
            None,
        )
        .map_err(|_| PrepareError::Error("server_unavailable"))?;
    let response = receive
        .recv_timeout(Duration::from_secs(2))
        .map_err(|error| match error {
            std::sync::mpsc::RecvTimeoutError::Timeout => PrepareError::Pending,
            std::sync::mpsc::RecvTimeoutError::Disconnected => {
                PrepareError::Error("server_unavailable")
            }
        })?;
    capture.0.get().cloned().ok_or(PrepareError::Api(response))
}

pub(super) fn lookup_link_source(
    pane_id: &str,
    file_id: &str,
    api_tx: &ApiRequestSender,
    private: &mut Option<bool>,
    audit: Option<super::LookupAudit>,
) -> Result<Option<super::FileLookup>, super::open::Failure> {
    use super::open::Failure;
    let context = match lookup_pane_with_audit(String::new(), pane_id.to_owned(), api_tx, audit) {
        Ok(context) => context,
        Err(PrepareError::Api(_)) => {
            *private = Some(crate::api::private_panes::held());
            return Ok(None);
        }
        Err(_) => return Err(Failure::Busy),
    };
    let Some(table) = context.table.upgrade().filter(|table| !table.is_retired()) else {
        return Ok(None);
    };
    *private = Some(table.private);
    Ok(table.lookup_for_open(file_id).map(|mut file| {
        file.context = Some(context);
        file
    }))
}

pub(super) fn reached_link(
    table: &PaneFiles,
    context: &Context,
    path: &Path,
    policy: &policy::Policy,
) -> Option<(Repository, PathBuf)> {
    let root = Repository::discover(path.parent()?, policy).ok()?.root;
    let cwd = context.working_folder();
    let repo = checkouts::reached(table, context, cwd.as_deref(), &root, policy)?;
    let cwd = cwd.unwrap_or_else(|| repo.root.clone());
    Some((repo, cwd))
}

pub(super) struct LinkReach<'a> {
    reach: checkouts::Reach,
    walk: checkouts::Walk<'a>,
}

impl<'a> LinkReach<'a> {
    pub(super) fn new(context: &Context, table: &PaneFiles, policy: &'a policy::Policy) -> Self {
        let cwd = context.working_folder();
        let family = checkouts::resolve_family(context, policy);
        let written = context.written.view_for_policy(policy);
        let reach = checkouts::reach(cwd.as_deref(), &family, table, policy, &written);
        Self {
            reach,
            walk: checkouts::Walk::new(policy),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.reach.repositories.is_empty()
    }

    pub(super) fn checkout(&mut self, file: &Path) -> Option<PathBuf> {
        let root = self.walk.root_of(file.parent()?)?;
        let repo = self.walk.repository(&root)?;
        // Reach is granted by the repository's common directory, including
        // its clean linked worktrees once their checkout is judged.
        self.reach
            .repositories
            .iter()
            .any(|held| held.common_dir == repo.common_dir)
            .then_some(root)
    }
}

fn prepare(
    lane: Lane,
    context: Context,
    params: QueryParams,
    listing: Arc<Listing>,
    access: Arc<OpenState>,
) -> Result<Prepared, PrepareError> {
    let table = context
        .table
        .upgrade()
        .filter(|table| !table.is_retired())
        .ok_or(PrepareError::Error("pane_not_found"))?;
    let link_id = match &params {
        QueryParams::Hunks(id) if super::links::is_link(id) => Some(id),
        _ => None,
    };
    let listed = match &params {
        QueryParams::List { .. } => None,
        QueryParams::Hunks(_) if link_id.is_some() => None,
        QueryParams::Open(id) | QueryParams::Hunks(id) => Some(
            table
                .changed_ids
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .lookup(id)
                .ok_or(PrepareError::Error("change_unknown"))?,
        ),
    };
    let policy = listing.policy.get().ok_or(PrepareError::Pending)?;
    // A changed file's id names its own checkout.
    let (repo, cwd, linked_path) = match (&listed, &params, link_id) {
        (Some(listed), _, _) => {
            let cwd = context.working_folder();
            let repo = checkouts::reached(
                &table,
                &context,
                cwd.as_deref(),
                &listed.checkout,
                &policy.policy,
            )
            .ok_or(PrepareError::Error("change_unknown"))?;
            let cwd = cwd.unwrap_or_else(|| repo.root.clone());
            (repo, cwd, None)
        }
        (_, _, Some(link_id)) => {
            let linked =
                search::resolve_file(&context, &table, link_id, &listing).map_err(|error| {
                    match error {
                        PrepareError::Error("file_gone") => PrepareError::Error("change_gone"),
                        PrepareError::Error("file_refused") => {
                            PrepareError::Error("change_refused")
                        }
                        PrepareError::Error("file_unknown") | PrepareError::NoCheckout(_) => {
                            PrepareError::Error("change_unknown")
                        }
                        other => other,
                    }
                })?;
            (linked.repo, linked.cwd, Some(linked.path))
        }
        (None, QueryParams::List { checkout, .. }, _) => {
            let (repo, cwd) =
                chosen_checkout(&context, &table, checkout.as_deref(), &policy.policy)?;
            (repo, cwd, None)
        }
        (None, _, _) => return Err(PrepareError::Error("change_unknown")),
    };
    let root = repo.root.clone();
    let grant = match &params {
        QueryParams::List { .. } => checkouts::Grant::check(&repo, &policy.policy),
        _ => None,
    };
    let own = grant.is_some() && context.is_own_checkout(&repo, &policy.policy);
    if listed.as_ref().is_some_and(|path| path.checkout != root) {
        return Err(PrepareError::Error("change_gone"));
    }
    if listed
        .as_ref()
        .is_some_and(|path| !policy.policy.allows_file_alias(&path.listed()))
    {
        return Err(PrepareError::Error("change_refused"));
    }
    let query = match (params, listed, linked_path) {
        (QueryParams::List { count_only, .. }, _, _) => Query::List { count_only },
        (QueryParams::Open(_), Some(listed), _) => Query::Open(listed.path),
        (QueryParams::Hunks(_), Some(listed), _) => Query::Hunks(listed.path),
        (QueryParams::Hunks(_), _, Some(path)) => Query::Hunks(path),
        _ => return Err(PrepareError::Error("change_unknown")),
    };
    if let Some(path) = query.path() {
        if !checkout::allowed(&policy.policy, &root.join(path), true) {
            return Err(PrepareError::Error("change_refused"));
        }
    }
    let work = Work {
        checkout_id: checkout_id(&root),
        repo: repo.clone(),
        query,
        listing,
        owner: context.table,
        access: access.clone(),
    };
    let mut submission = lane
        .submit(work.clone())
        .ok_or(PrepareError::Error("changes_busy"))?;
    if let Some(Answer::Opened { target, .. } | Answer::Marked { target, .. }) =
        submission.kept.as_ref().map(|ready| &*ready.answer)
    {
        if !target.allowed(&root, &policy.policy) {
            return Err(PrepareError::Error("change_refused"));
        }
    }
    if let (Some(path), Some(ready)) = (work.query.path(), &submission.kept) {
        let stamps = match ready.answer.as_ref() {
            Answer::Opened {
                observed_version,
                comparison,
                inputs,
                ..
            }
            | Answer::Marked {
                observed_version,
                comparison,
                inputs,
                ..
            }
            | Answer::ChangeGone {
                observed_version,
                comparison,
                inputs,
            } => Some((observed_version, comparison, inputs)),
            _ => None,
        };
        let working = root.join(path);
        let valid = !working
            .symlink_metadata()
            .is_ok_and(|stat| stat.is_symlink())
            && stamps.is_some_and(|(version, comparison, inputs)| {
                comparison.is_some()
                    && inputs.is_some()
                    && checkout::snapshot::HunkInputs::read(&repo, path) == *inputs
                    && checkout::snapshot::ComparisonStamp::read(&repo) == *comparison
                    && access.working_version(&policy.policy, &working) == *version
            });
        if !valid {
            if submission.flight.is_some() {
                submission.kept = None;
            } else {
                submission = lane
                    .submit_uncached(work)
                    .ok_or(PrepareError::Error("changes_busy"))?;
            }
        }
    }
    Ok(Prepared {
        root,
        cwd,
        table,
        submission,
        grant,
        own,
    })
}

fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

fn checkout_id(root: &Path) -> String {
    let mut hash = Sha256::new();
    hash.update(b"herdr-checkout-v1\0");
    hash.update(root.as_os_str().as_encoded_bytes());
    format!("c_{}", URL_SAFE_NO_PAD.encode(&hash.finalize()[..16]))
}

fn file_rows_from<'a>(
    rows: impl Iterator<Item = &'a checkout::Row>,
    root: &Path,
    cwd: Option<&Path>,
    table: &PaneFiles,
    listing: &Listing,
    written: Option<&View>,
) -> Vec<ChangedFile> {
    let mut table = table
        .changed_ids
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let policy = listing.policy.get();
    let files: Vec<_> = rows
        .filter_map(|row| {
            let target = &row.target;
            let path = target.path.to_string_lossy().into_owned();
            let full = root.join(&target.path);
            let printed = match cwd.and_then(|cwd| full.strip_prefix(cwd).ok()) {
                Some(relative) => relative.to_string_lossy().into_owned(),
                None => policy.as_ref()?.policy.display_path(&full),
            };
            let id = table.remember(ChangedPath {
                checkout: root.to_path_buf(),
                path: target.path.clone(),
                spelling: None,
            })?;
            Some(ChangedFile {
                id,
                path,
                printed,
                kind: target.kind,
                from: target
                    .from
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
                added: row.counts.map(|counts| counts.0),
                removed: row.counts.map(|counts| counts.1),
                binary: row.binary,
                untracked: target.untracked,
                uncommitted: row.uncommitted,
                hash: row.hash.clone(),
                written: written.is_some_and(|view| view.contains(&full)),
            })
        })
        .collect();
    table.evict_oldest_except(files.iter().map(|file| file.id.as_str()));
    files
}

fn empty(count_only: bool) -> PaneChangeList {
    PaneChangeList {
        checkout: None,
        files: (!count_only).then(Vec::new),
        total: 0,
        hidden: 0,
        partial: false,
        age_ms: 0,
        took_ms: 0,
        retry_ms: None,
        reason: None,
        written: None,
        agent: None,
    }
}

fn list_reply(id: String, mut list: PaneChangeList, written: Option<&View>) -> String {
    list.written = written.and_then(View::status);
    if list.written == Some(WrittenState::Reading) {
        list.retry_ms = Some(RETRY_MS);
    }
    reply(id, ResponseResult::PaneChanges(list))
}

fn pending(id: String, params: QueryParams, written: Option<&View>) -> String {
    match params {
        QueryParams::List { count_only, .. } => {
            let mut list = empty(count_only);
            list.partial = true;
            list.retry_ms = Some(RETRY_MS);
            list_reply(id, list, written.filter(|_| !count_only))
        }
        QueryParams::Open(change_id) => reply(
            id,
            ResponseResult::PaneChange(PaneChange {
                id: change_id,
                result: ChangeOpenResult::Pending {
                    pending: true,
                    retry_ms: RETRY_MS,
                },
            }),
        ),
        QueryParams::Hunks(change_id) => reply(
            id,
            ResponseResult::PaneChangeHunks(PaneChangeHunks {
                id: change_id,
                result: ChangeHunksResult::Pending {
                    pending: true,
                    retry_ms: RETRY_MS,
                },
            }),
        ),
    }
}

fn no_checkout(
    id: String,
    params: &QueryParams,
    reason: ChangeListReason,
    written: Option<&View>,
) -> String {
    match params {
        QueryParams::List { count_only, .. } => {
            let mut list = empty(*count_only);
            list.reason = Some(reason);
            let written = written.filter(|_| !*count_only);
            if written.and_then(View::status) == Some(WrittenState::Ready)
                && reason == ChangeListReason::NoCheckout
            {
                list.agent = Some(0);
            }
            list_reply(id, list, written)
        }
        QueryParams::Open(_) | QueryParams::Hunks(_) => failure(id, "change_gone"),
    }
}

fn repository_refused(id: String, params: &QueryParams, written: Option<&View>) -> String {
    match params {
        QueryParams::List { .. } => no_checkout(id, params, ChangeListReason::NoCheckout, written),
        QueryParams::Open(_) | QueryParams::Hunks(_) => failure(id, "change_refused"),
    }
}

fn reply(id: String, result: ResponseResult) -> String {
    serde_json::to_string(&SuccessResponse { id, result }).unwrap_or_default()
}

fn failure(id: String, code: &str) -> String {
    let message = match code {
        "named_files_off" => "named files are disabled",
        "pane_not_found" => "pane not found",
        "change_unknown" => "unknown changed file",
        "change_gone" => "file no longer differs",
        "changes_busy" => "change review is busy",
        "git_failed" => "git could not compute the change",
        "server_unavailable" => "pane lookup is unavailable",
        "checkout_unknown" => "unknown checkout",
        "folder_unknown" => "unknown folder",
        "commit_unknown" => "unknown commit",
        "commit_gone" => "commit no longer exists",
        "file_unknown" => "the file id is unknown for this pane",
        "file_refused" => "the file is not available for hand-over",
        "file_gone" => "the file no longer exists",
        "file_busy" => "the server is at its limit of file reads",
        "file_too_large" => "the file exceeds the export ceiling",
        "file_changed" => "the file changed since it was read",
        "invalid_params" => "the requested place or file id is invalid",
        _ => "changed file could not be handed over",
    };
    error_response_json(id, code, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_known_change_is_pending_until_the_reloaded_policy_is_published() {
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
            reach: Default::default(),
            table: Arc::downgrade(&table),
            written: super::super::WrittenFamily::default(),
        };
        let listing = Arc::new(Listing::default());
        for params in [QueryParams::Open(id.clone()), QueryParams::Hunks(id)] {
            let result = prepare(
                Lane::default(),
                context.clone(),
                params,
                listing.clone(),
                Arc::default(),
            );
            assert!(matches!(result, Err(PrepareError::Pending)));
        }
    }

    #[test]
    fn pane_authority_one_resolver_per_waiting_pane() {
        let (api, mut inbox) = crate::api::request_channel();
        let shared = SharedNamedFiles::default();
        for name in ["waiting", "waiting", "waiting", "waiting", "other"] {
            let response = handle_work(
                name.into(),
                crate::api::schema::PaneWorkParams {
                    pane_id: name.into(),
                    count_only: true,
                },
                &api,
                &shared,
            );
            let result: serde_json::Value = serde_json::from_str(&response).unwrap();
            assert_eq!(result["result"]["retry_ms"], RETRY_MS, "{response}");
        }
        let mut looked_up = Vec::new();
        while let Ok(msg) = inbox.try_recv() {
            looked_up.push(msg.request.id);
            let _ = msg.respond_to.send(String::new());
        }
        assert_eq!(looked_up, ["waiting", "other"]);
    }

    #[test]
    fn pane_changes_can_answer_pending_while_the_app_is_still_looking_up_the_pane() {
        let (api, mut inbox) = crate::api::request_channel();
        let shared = SharedNamedFiles::default();
        let response = handle_changes(
            "test".into(),
            PaneChangesParams {
                pane_id: "pane".into(),
                count_only: true,
                checkout_id: None,
            },
            &api,
            &shared,
        );
        let reply: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneChanges(list) = reply.result else {
            panic!("{response}")
        };
        assert!(list.partial);
        assert_eq!(list.retry_ms, Some(RETRY_MS));
        assert!(inbox
            .try_recv()
            .unwrap()
            .respond_to
            .send(String::new())
            .is_ok());
    }
}
