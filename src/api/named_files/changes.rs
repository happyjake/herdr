mod checkout;
mod git_lane;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use sha2::{Digest, Sha256};

use crate::api::{
    schema::{
        ChangeListReason, ChangeOpenResult, ChangedFile, Method, PaneChange, PaneChangeList,
        PaneChangeOpenParams, PaneChangesParams, Request, ResponseResult, SuccessResponse,
    },
    server::{dispatch_to_app_with_timeout, error_response_json},
    ApiRequestSender,
};
use crate::pane::PaneProcessProbe;
use crate::workspace::git_worktree_info;

use super::{Listing, PaneFiles, SharedNamedFiles};
use checkout::{ms, Answer, Query, Work};
pub(super) use git_lane::Lane;

const HOLD: Duration = Duration::from_millis(250);
const REPLY_RESERVE: Duration = Duration::from_millis(20);
const RETRY_MS: u64 = 500;

#[derive(Clone, Debug, Default)]
pub(crate) struct PaneChangesCapture(Arc<OnceLock<Context>>);

#[derive(Debug, Clone)]
struct Context {
    probe: Option<PaneProcessProbe>,
    cwd: Option<PathBuf>,
    table: Weak<PaneFiles>,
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
        probe: Option<PaneProcessProbe>,
        cwd: Option<PathBuf>,
        table: &Arc<PaneFiles>,
    ) {
        let _ = self.0.set(Context {
            probe,
            cwd,
            table: Arc::downgrade(table),
        });
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ChangedPath {
    checkout: PathBuf,
    path: PathBuf,
}

#[derive(Debug, Default)]
pub(super) struct IdTable {
    ids: HashMap<String, ChangedPath>,
    paths: HashMap<ChangedPath, String>,
    oldest: VecDeque<String>,
}

impl IdTable {
    fn remember(&mut self, path: ChangedPath) -> Option<String> {
        if let Some(id) = self.paths.get(&path) {
            return Some(id.clone());
        }
        let id = loop {
            let mut bytes = [0; 16];
            getrandom::fill(&mut bytes).ok()?;
            let id = format!("g_{}", URL_SAFE_NO_PAD.encode(bytes));
            if !self.ids.contains_key(&id) {
                break id;
            }
        };
        self.ids.insert(id.clone(), path.clone());
        self.paths.insert(path, id.clone());
        self.oldest.push_back(id.clone());
        if self.oldest.len() > super::MAX_PANE_FILES {
            if let Some(oldest) = self.oldest.pop_front() {
                if let Some(path) = self.ids.remove(&oldest) {
                    self.paths.remove(&path);
                }
            }
        }
        Some(id)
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
        QueryParams::List { count_only },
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
    handle(
        id,
        params.pane_id,
        QueryParams::Open(params.id),
        api_tx,
        shared,
    )
}

enum QueryParams {
    List { count_only: bool },
    Open(String),
}

enum PrepareError {
    NoCheckout(ChangeListReason),
    Gone,
    Busy,
}

struct Prepared {
    root: PathBuf,
    cwd: PathBuf,
    flight: Arc<git_lane::Flight>,
}

fn handle(
    id: String,
    pane_id: String,
    params: QueryParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    // Serialization and the socket write also use time on the connection.
    let deadline = Instant::now() + (HOLD - REPLY_RESERVE);
    let listing = shared.current();
    if !listing.config.enabled {
        return failure(id, "named_files_off");
    }
    let capture = PaneChangesCapture::default();
    let response = dispatch_to_app_with_timeout(
        Request {
            id: id.clone(),
            method: Method::InternalPaneChanges {
                pane_id,
                capture: capture.clone(),
            },
        },
        api_tx,
        Some(remaining(deadline)),
    );
    let Some(context) = capture.0.get() else {
        return response;
    };
    let Some(table) = context.table.upgrade().filter(|table| !table.is_retired()) else {
        return failure(id, "pane_not_found");
    };
    let listed = if let QueryParams::Open(change_id) = &params {
        let table = table
            .changed_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(path) = table.ids.get(change_id) else {
            return failure(id, "change_unknown");
        };
        Some(path.clone())
    } else {
        None
    };
    let query = match &params {
        QueryParams::List { count_only } => Query::List {
            count_only: *count_only,
        },
        QueryParams::Open(_) => {
            let Some(listed) = &listed else {
                return failure(id, "change_unknown");
            };
            Query::Open(listed.path.clone())
        }
    };
    let lane = shared.changes.clone();
    let context = context.clone();
    let policy = listing.clone();
    let Some(receiver) = shared
        .changes
        .resolve(move || prepare(lane, context, query, listed, policy))
    else {
        return failure(id, "changes_busy");
    };
    let Prepared { root, cwd, flight } = match receiver.recv_timeout(remaining(deadline)) {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(PrepareError::NoCheckout(reason))) => return no_checkout(id, &params, reason),
        Ok(Err(PrepareError::Gone)) => return failure(id, "change_gone"),
        Ok(Err(PrepareError::Busy)) => return failure(id, "changes_busy"),
        Err(_) => return pending(id, params),
    };
    let answer = flight.wait(remaining(deadline));
    if table.is_retired() {
        return failure(id, "pane_not_found");
    }
    let current = shared.current();
    if !current.config.enabled {
        return failure(id, "named_files_off");
    }
    if !Arc::ptr_eq(&current, &listing) {
        return pending(id, params);
    }
    let partial = flight.partial();
    let list_reply = |report: &checkout::Report, count_only: bool, cached: bool, partial: bool| {
        ResponseResult::PaneChanges(PaneChangeList {
            checkout: Some(report.checkout.clone()),
            files: (!count_only).then(|| file_rows(report, &root, &cwd, &table, &listing)),
            total: report.total,
            hidden: report.hidden,
            partial,
            age_ms: if cached {
                ms(report.finished.elapsed())
            } else {
                0
            },
            took_ms: report.took_ms,
            retry_ms: partial.then_some(RETRY_MS),
            reason: None,
        })
    };
    match (answer.as_deref(), params) {
        (Some(Answer::Listed(report, cached)), QueryParams::List { count_only }) => {
            reply(id, list_reply(report, count_only, *cached, false))
        }
        (None, QueryParams::List { count_only }) if partial.is_some() => match partial {
            Some(report) => reply(id, list_reply(&report, count_only, false, true)),
            None => pending(id, QueryParams::List { count_only }),
        },
        (Some(Answer::Opened(result)), QueryParams::Open(change_id)) => reply(
            id,
            ResponseResult::PaneChange(PaneChange {
                id: change_id,
                result: (**result).clone(),
            }),
        ),
        (Some(Answer::GitFailed(took)), QueryParams::List { count_only }) => {
            let mut list = empty(count_only);
            list.took_ms = *took;
            list.reason = Some(ChangeListReason::GitFailed);
            reply(id, ResponseResult::PaneChanges(list))
        }
        (Some(Answer::Refused), QueryParams::Open(_)) => failure(id, "change_refused"),
        (Some(Answer::Gone), QueryParams::Open(_)) => failure(id, "change_gone"),
        (Some(Answer::GitFailed(_)), QueryParams::Open(_)) => failure(id, "change_refused"),
        (_, params) => pending(id, params),
    }
}

fn prepare(
    lane: Lane,
    context: Context,
    query: Query,
    listed: Option<ChangedPath>,
    listing: Arc<Listing>,
) -> Result<Prepared, PrepareError> {
    let cwd = context
        .probe
        .as_ref()
        .and_then(PaneProcessProbe::working_folder)
        .or(context.cwd);
    let cwd = cwd
        .and_then(|cwd| cwd.canonicalize().ok())
        .ok_or(PrepareError::NoCheckout(ChangeListReason::NoCheckout))?;
    let Some(repo) = git_worktree_info(&cwd).filter(|repo| !repo.is_bare) else {
        let broken = cwd
            .ancestors()
            .any(|parent| parent.join(".git").symlink_metadata().is_ok());
        let reason = if broken {
            ChangeListReason::GitFailed
        } else {
            ChangeListReason::NoCheckout
        };
        return Err(PrepareError::NoCheckout(reason));
    };
    let root = repo.repo_root.clone();
    if listed.is_some_and(|path| path.checkout != root) {
        return Err(PrepareError::Gone);
    }
    let work = Work {
        checkout_id: checkout_id(&root),
        repo,
        query,
        listing,
        owner: context.table,
    };
    let flight = lane.submit(work).ok_or(PrepareError::Busy)?;
    Ok(Prepared { root, cwd, flight })
}

fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

fn checkout_id(root: &Path) -> String {
    static SECRET: OnceLock<[u8; 32]> = OnceLock::new();
    let secret = SECRET.get_or_init(|| {
        let mut secret = [0; 32];
        let _ = getrandom::fill(&mut secret);
        secret
    });
    let mut hash = Sha256::new();
    hash.update(secret);
    hash.update(root.as_os_str().as_encoded_bytes());
    format!("c_{}", URL_SAFE_NO_PAD.encode(&hash.finalize()[..16]))
}

fn file_rows(
    report: &checkout::Report,
    root: &Path,
    cwd: &Path,
    table: &PaneFiles,
    listing: &Listing,
) -> Vec<ChangedFile> {
    let mut table = table
        .changed_ids
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let policy = listing.policy.get();
    report
        .rows
        .iter()
        .filter_map(|row| {
            let path = row.path.to_string_lossy().into_owned();
            let full = root.join(&row.path);
            let printed = match full.strip_prefix(cwd) {
                Ok(relative) => relative.to_string_lossy().into_owned(),
                Err(_) => policy.as_ref()?.policy.display_path(&full),
            };
            let id = table.remember(ChangedPath {
                checkout: root.to_path_buf(),
                path: row.path.clone(),
            })?;
            Some(ChangedFile {
                id,
                path,
                printed,
                kind: row.kind,
                from: row
                    .from
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
                added: row.counts.map(|counts| counts.0),
                removed: row.counts.map(|counts| counts.1),
                binary: row.binary,
                untracked: row.untracked,
                uncommitted: row.uncommitted,
            })
        })
        .collect()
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
    }
}

fn pending(id: String, params: QueryParams) -> String {
    match params {
        QueryParams::List { count_only } => {
            let mut list = empty(count_only);
            list.partial = true;
            list.retry_ms = Some(RETRY_MS);
            reply(id, ResponseResult::PaneChanges(list))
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
    }
}

fn no_checkout(id: String, params: &QueryParams, reason: ChangeListReason) -> String {
    match params {
        QueryParams::List { count_only } => {
            let mut list = empty(*count_only);
            list.reason = Some(reason);
            reply(id, ResponseResult::PaneChanges(list))
        }
        QueryParams::Open(_) => failure(id, "change_gone"),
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
        _ => "changed file could not be handed over",
    };
    error_response_json(id, code, message.into())
}
