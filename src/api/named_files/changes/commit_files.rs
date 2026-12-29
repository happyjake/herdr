//! Immutable file ids, listings and preview operations for a pane's commit.
mod blob;
mod diff;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::api::schema::{
    ChangeHunksResult, ChangeOpenResult, CommitFile, PaneChange, PaneChangeHunks,
    PaneCommitCardParams, PaneCommitFiles, PaneFileChunkParams, PaneFileLinksParams,
    PaneFileOpenParams, ResponseResult,
};
use crate::api::ApiRequestSender;

use super::super::{Listing, PaneFiles, SharedNamedFiles};
use super::checkout::{Answer, Query, Work};
use super::commits::ObjectStamp;
use super::git_lane::{Lane, Ready};
use super::repository::Repository;
use super::{checkout_id, failure, named_commits, remaining, reply, PrepareError, HOLD, RETRY_MS};

pub(super) use blob::{read_blob, BlobQuery, Bytes, BytesCache};
pub(super) use diff::{read_files, read_patch, Diff, Files, PatchQuery};

const FILES_LIMIT: usize = 200;
const IDS_LIMIT: usize = 2048;
const ID_PREFIX: &str = "g_commit_";
// The work survives a pending reply. Leave room in the hold for the
// connection to wake up, serialize, and start writing under load.
const WAIT: Duration = HOLD.saturating_sub(Duration::from_millis(80));

pub(in crate::api) fn is_commit_file(id: &str) -> bool {
    id.starts_with(ID_PREFIX) && id.len() != "g_".len() + 22
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    root: PathBuf,
    checked_repo: Repository,
    commit_id: String,
    commit: String,
    stamp: Option<ObjectStamp>,
    parent: Option<String>,
    at: i64,
    row: diff::Row,
}

#[derive(Default)]
pub(super) struct Visibility {
    held: Option<View>,
    running: bool,
}

impl std::fmt::Debug for Visibility {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Visibility").finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct View {
    listing: Weak<Listing>,
    at: Instant,
    root: PathBuf,
    visible: Arc<Vec<usize>>,
}

fn visible_rows(
    lane: &Lane,
    pane: &PaneFiles,
    listing: &Arc<Listing>,
    files: &Arc<Files>,
    root: &Path,
) -> Result<(Vec<diff::Row>, usize), PrepareError> {
    let allowed = |row: &diff::Row| {
        listing
            .policy
            .get()
            .is_some_and(|policy| row.target.allowed_in_commit(root, &policy.policy))
    };
    if files.rows.len() <= FILES_LIMIT {
        let rows: Vec<_> = files
            .rows
            .iter()
            .filter(|row| allowed(row))
            .cloned()
            .collect();
        let total = rows.len();
        return Ok((rows, total));
    }

    let held = {
        let mut state = files
            .visibility
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let held = state
            .held
            .clone()
            .filter(|view| view.root == root && view.listing.ptr_eq(&Arc::downgrade(listing)));
        if held.is_none() {
            if state.running {
                return Err(PrepareError::Pending);
            }
            state.running = true;
        }
        held
    };
    // Finish a cold judgment even if the requesting connection used up its
    // hold. A retry can use it without walking the complete listing again.
    let held = held.unwrap_or_else(|| judge_visibility(listing, files, root));
    let mut total = held.visible.len();
    let visible: Vec<_> = held
        .visible
        .iter()
        .take(FILES_LIMIT * 2)
        .filter_map(|&index| {
            let row = &files.rows[index];
            if allowed(row) {
                Some(row.clone())
            } else {
                total -= 1;
                None
            }
        })
        .take(FILES_LIMIT)
        .collect();
    if total != held.visible.len() || held.at.elapsed() >= Duration::from_secs(5) {
        let mut state = files
            .visibility
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !state.running {
            state.running = true;
            let request_listing = listing.clone();
            let request_files = files.clone();
            let root = root.to_owned();
            if lane
                .resolve_disk(
                    pane,
                    listing
                        .policy
                        .get()
                        .is_some_and(|s| s.policy.in_area(&root)),
                    move || judge_visibility(&request_listing, &request_files, &root),
                )
                .is_none()
            {
                state.running = false;
            }
        }
    }
    Ok((visible, total))
}

fn judge_visibility(listing: &Arc<Listing>, files: &Files, root: &Path) -> View {
    let policy = listing.policy.get();
    let visible = files
        .rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            row.target
                .allowed_in_commit(root, &policy.as_ref()?.policy)
                .then_some(index)
        })
        .collect();
    let view = View {
        visible: Arc::new(visible),
        at: Instant::now(),
        root: root.to_owned(),
        listing: Arc::downgrade(listing),
    };
    let mut state = files
        .visibility
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    state.held = Some(view.clone());
    state.running = false;
    view
}

#[derive(Debug, Default)]
pub(in crate::api::named_files) struct CommitFileTable {
    entries: HashMap<String, Entry>,
    order: VecDeque<String>,
}

impl CommitFileTable {
    pub(super) fn contains(&self, id: &str) -> bool {
        self.entries.contains_key(id)
    }

    fn give(&mut self, entry: Entry) -> String {
        // The commit id is pane-local. Hash the complete platform path to
        // keep distinct non-UTF-8 names distinct as well.
        let mut digest = Sha256::new();
        digest.update(entry.commit_id.as_bytes());
        digest.update([0]);
        digest.update(entry.commit.as_bytes());
        digest.update([0]);
        digest.update(entry.root.as_os_str().as_encoded_bytes());
        digest.update([0]);
        digest.update(entry.row.target.path.as_os_str().as_encoded_bytes());
        let id = format!("{ID_PREFIX}{:x}", digest.finalize());
        self.order.retain(|known| known != &id);
        self.order.push_back(id.clone());
        self.entries.insert(id.clone(), entry);
        if self.order.len() > IDS_LIMIT {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
        id
    }

    fn lookup(&mut self, id: &str) -> Option<Entry> {
        let entry = self.entries.get(id)?.clone();
        self.order.retain(|known| known != id);
        self.order.push_back(id.to_owned());
        Some(entry)
    }
}

fn version(commit: &str, blob: &str, path: &Path) -> String {
    let mut digest = Sha256::new();
    digest.update(commit.as_bytes());
    digest.update([0]);
    digest.update(blob.as_bytes());
    digest.update([0]);
    digest.update(path.as_os_str().as_encoded_bytes());
    format!("v_{:x}", digest.finalize())
}

fn submit(
    lane: &Lane,
    shared: &SharedNamedFiles,
    listing: &Arc<Listing>,
    table: &Arc<PaneFiles>,
    repo: Repository,
    query: Query,
    deadline: Instant,
) -> Option<Ready> {
    let work = Work {
        checkout_id: checkout_id(&repo.root),
        repo,
        query,
        listing: listing.clone(),
        owner: Arc::downgrade(table),
        access: shared.access.clone(),
    };
    let submission = lane.submit(work)?;
    submission
        .kept
        .or_else(|| submission.flight?.wait(remaining(deadline)))
}

fn pending_files(id: String) -> String {
    reply(
        id,
        ResponseResult::PaneCommitFiles(PaneCommitFiles::Pending {
            pending: true,
            retry_ms: RETRY_MS,
        }),
    )
}

pub(in crate::api) fn handle_commit_files(
    id: String,
    params: PaneCommitCardParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    let deadline = Instant::now() + WAIT;
    let listing = shared.current();
    if !listing.config.enabled {
        return failure(id, "named_files_off");
    }
    let resolve = shared
        .changes
        .pane_request(&id, &params.pane_id, api_tx, &listing, deadline);
    let job = {
        let shared = shared.clone();
        move |context: super::Context, listing: Arc<Listing>| {
            let table = pane_table(&context)?;
            let commit = table
                .commits
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .lookup(&params.id)
                .ok_or(PrepareError::Error("commit_unknown"))?;
            let policy = listing.policy.get().ok_or(PrepareError::Pending)?;
            let policy = &policy.policy;
            if context.reach.partial() && !commit.checked_repo.in_area(policy) {
                return Err(PrepareError::Pending);
            }
            let repo = named_commits::reached_commit(&table, &context, &commit, policy)
                .filter(|repo| repo.shares_checked_objects(&commit.checked_repo))
                .ok_or(PrepareError::Error("commit_unknown"))?;
            let stamp = ObjectStamp::read(&repo, &commit.oid);
            let files = match commit.files {
                Some((kept, files)) if kept == stamp => files,
                _ => {
                    let ready = submit(
                        &shared.changes,
                        &shared,
                        &listing,
                        &table,
                        repo.clone(),
                        Query::CommitFiles {
                            oid: commit.oid.clone(),
                            stamp: stamp.clone(),
                        },
                        deadline,
                    )
                    .ok_or(PrepareError::Pending)?;
                    match ready.answer.as_ref() {
                        Answer::CommitFiles(files) => files.clone(),
                        answer => return Err(answer_error(answer)),
                    }
                }
            };
            table
                .commits
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .keep_files(&repo, &commit.oid, stamp.clone(), files.clone());

            let (visible, total) =
                visible_rows(&shared.changes, &table, &listing, &files, &repo.root)?;
            if table.is_retired() {
                return Err(PrepareError::Error("pane_not_found"));
            }
            if !listing.current_under(&shared.current()) {
                return Err(PrepareError::Pending);
            }
            let mut ids = table
                .commit_files
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let more = total > visible.len();
            let list = visible
                .into_iter()
                .map(|row| {
                    let id = ids.give(Entry {
                        root: repo.root.clone(),
                        checked_repo: repo.clone(),
                        commit_id: params.id.clone(),
                        commit: commit.oid.clone(),
                        stamp: stamp.clone(),
                        parent: files.parent.clone(),
                        at: commit.at,
                        row: row.clone(),
                    });
                    CommitFile {
                        id,
                        path: row.target.path.to_string_lossy().into_owned(),
                        kind: row.target.kind,
                        from: row
                            .target
                            .from
                            .as_deref()
                            .map(|path| path.to_string_lossy().into_owned()),
                        binary: row.binary,
                    }
                })
                .collect();
            Ok(PaneCommitFiles::Ready {
                files: list,
                total,
                hidden: files.rows.len() - total,
                more,
            })
        }
    };
    match resolve
        .resolve(job)
        .and_then(|result| result.recv_timeout(remaining(deadline)).ok())
    {
        Some(Ok(files)) => reply(id, ResponseResult::PaneCommitFiles(files)),
        Some(Err(PrepareError::Api(response))) => response,
        Some(Err(PrepareError::Error(code))) => failure(id, code),
        _ => pending_files(id),
    }
}

fn pane_table(context: &super::Context) -> Result<Arc<PaneFiles>, PrepareError> {
    context
        .table
        .upgrade()
        .filter(|table| !table.is_retired())
        .ok_or(PrepareError::Error("pane_not_found"))
}

fn answer_error(answer: &Answer) -> PrepareError {
    match answer {
        Answer::CommitGone => PrepareError::Error("commit_gone"),
        Answer::GitFailed(_) => PrepareError::Error("git_failed"),
        Answer::RepositoryRefused => PrepareError::Error("commit_unknown"),
        Answer::Refused => PrepareError::Error("change_refused"),
        _ => PrepareError::Pending,
    }
}

#[derive(Clone)]
enum Request {
    Diff { id: String, hunks: bool },
    Open(PaneFileOpenParams),
    Chunk(PaneFileChunkParams),
    Links(PaneFileLinksParams),
}

impl Request {
    fn id(&self) -> &str {
        match self {
            Self::Diff { id, .. } => id,
            Self::Open(params) => &params.file_id,
            Self::Chunk(params) => &params.file_id,
            Self::Links(params) => &params.file_id,
        }
    }

    fn pending(self, request: String) -> String {
        match self {
            Self::Diff { id, hunks: true } => reply(
                request,
                ResponseResult::PaneChangeHunks(PaneChangeHunks {
                    id,
                    result: ChangeHunksResult::Pending {
                        pending: true,
                        retry_ms: RETRY_MS,
                    },
                }),
            ),
            Self::Diff { id, hunks: false } => reply(
                request,
                ResponseResult::PaneChange(PaneChange {
                    id,
                    result: ChangeOpenResult::Pending {
                        pending: true,
                        retry_ms: RETRY_MS,
                    },
                }),
            ),
            Self::Open(_) | Self::Chunk(_) => failure(request, "file_busy"),
            Self::Links(params) => super::super::links::pending(&request, params.version),
        }
    }
}

pub(super) fn handle_diff(
    id: String,
    pane: String,
    file: String,
    hunks: bool,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    handle(id, pane, Request::Diff { id: file, hunks }, api_tx, shared)
}

pub(in crate::api) fn handle_open(
    id: String,
    params: PaneFileOpenParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    handle(
        id,
        params.pane_id.clone(),
        Request::Open(params),
        api_tx,
        shared,
    )
}

pub(in crate::api) fn handle_chunk(
    id: String,
    params: PaneFileChunkParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    handle(
        id,
        params.pane_id.clone(),
        Request::Chunk(params),
        api_tx,
        shared,
    )
}

pub(in crate::api::named_files) fn handle_links(
    id: String,
    params: PaneFileLinksParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    handle(
        id,
        params.pane_id.clone(),
        Request::Links(params),
        api_tx,
        shared,
    )
}

pub(in crate::api) fn unsupported(
    id: String,
    pane: String,
    file: String,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    if !shared.enabled() {
        return failure(id, "named_files_off");
    }
    let start = Instant::now();
    let Some(resolved) = shared
        .changes
        .pane_request(&id, &pane, api_tx, &shared.current(), start + HOLD)
        .resolve(move |context, _| {
            let table = pane_table(&context)?;
            let held = table
                .commit_files
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&file);
            Ok(held)
        })
    else {
        return failure(id, "changes_busy");
    };
    match resolved.recv_timeout(remaining(start + HOLD)) {
        Ok(Ok(true)) => failure(id, "invalid_params"),
        Ok(Ok(false)) => failure(id, "change_unknown"),
        Ok(Err(PrepareError::Api(response))) => response,
        Ok(Err(PrepareError::Error(code))) => failure(id, code),
        _ => failure(id, "changes_busy"),
    }
}

fn handle(
    id: String,
    pane: String,
    request: Request,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    let deadline = Instant::now() + WAIT;
    let listing = shared.current();
    if !listing.config.enabled {
        return failure(id, "named_files_off");
    }
    if matches!(&request, Request::Open(params)
        if params.place == Some(crate::api::schema::PaneFilePlace::ConflictingSelectors))
    {
        return failure(id, "invalid_params");
    }
    let resolve = shared
        .changes
        .pane_request(&id, &pane, api_tx, &listing, deadline);
    // Only an external preview can spend extra time on reach. Keep the
    // ordinary Git hold for local previews and patch requests.
    let extended = Arc::new(OnceLock::new());
    let scope = {
        let extended = extended.clone();
        let file = request.id().to_owned();
        let preview = !matches!(request, Request::Diff { .. });
        move |context: &super::Context, base: &Arc<Listing>| {
            let table = pane_table(context)?;
            let entry = table
                .commit_files
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .lookup(&file)
                .ok_or(PrepareError::Error("change_unknown"))?;
            let snapshot = base.policy.get().ok_or(PrepareError::Pending)?;
            let external = !entry.checked_repo.in_area(&snapshot.policy);
            let (listing, deadline) = if preview && external {
                let _ = extended.set(Instant::now() + super::super::reach::FILE_HOLD + WAIT);
                let listing = context
                    .external_file_listing(base)
                    .ok_or(PrepareError::Error("file_busy"))?;
                (listing, Instant::now() + WAIT)
            } else {
                let listing = context.listing(base);
                if external && context.reach.partial() {
                    return Err(PrepareError::Pending);
                }
                (listing, deadline)
            };
            Ok((listing, (entry, deadline)))
        }
    };
    let job = {
        let response_id = id.clone();
        let request = request.clone();
        let shared = shared.clone();
        move |context: super::Context,
              listing: Arc<Listing>,
              (entry, deadline): (Entry, Instant)| {
            let table = pane_table(&context)?;
            let policy = listing.policy.get().ok_or(PrepareError::Pending)?;
            let policy = &policy.policy;
            let repo = named_commits::reached(&table, &context, &entry.root, policy)
                .filter(|repo| repo == &entry.checked_repo)
                .ok_or(PrepareError::Error("commit_unknown"))?;
            if !entry.row.target.allowed_in_commit(&entry.root, policy) {
                return Err(PrepareError::Error("change_refused"));
            }
            let stamp = ObjectStamp::read(&repo, &entry.commit);
            let mut tracker_folder = None;
            let result = match request {
                Request::Diff { id, hunks } => {
                    let ready = submit(
                        &shared.changes,
                        &shared,
                        &listing,
                        &table,
                        repo,
                        Query::CommitFilePatch(Box::new(PatchQuery {
                            entry,
                            hunks,
                            stamp,
                        })),
                        deadline,
                    )
                    .ok_or(PrepareError::Pending)?;
                    match ready.answer.as_ref() {
                        Answer::CommitFilePatch(diff) => match diff.as_ref() {
                            Diff::Hunks(hunks) => reply(
                                response_id,
                                ResponseResult::PaneChangeHunks(PaneChangeHunks {
                                    id,
                                    result: ChangeHunksResult::Ready(Box::new(hunks.clone())),
                                }),
                            ),
                            Diff::Patch(patch) => reply(
                                response_id,
                                ResponseResult::PaneChange(PaneChange {
                                    id,
                                    result: patch.clone(),
                                }),
                            ),
                        },
                        answer => return Err(answer_error(answer)),
                    }
                }
                request => {
                    let oid = entry
                        .row
                        .new
                        .as_deref()
                        .filter(|_| entry.row.new_mode != "160000")
                        .ok_or(PrepareError::Error("file_gone"))?;
                    let version = version(&entry.commit, oid, &entry.row.target.path);
                    let slice = match &request {
                        Request::Chunk(params) => {
                            if params.version != version {
                                return Err(PrepareError::Error("invalid_params"));
                            }
                            blob::Slice::Chunk(params.offset)
                        }
                        Request::Open(params) => blob::Slice::Preview(params.place),
                        Request::Links(params) => {
                            if params.version != version {
                                return Err(PrepareError::Error("file_changed"));
                            }
                            blob::Slice::Metadata
                        }
                        Request::Diff { .. } => unreachable!(),
                    };
                    let query = BlobQuery {
                        oid: oid.to_owned(),
                        commit: entry.commit.clone(),
                        root: repo.root.clone(),
                        stamp,
                        slice,
                    };
                    let cache = &shared.changes.commit_bytes;
                    let read_bytes = || {
                        if let Some(bytes) = cache.get(&query) {
                            return Ok(bytes);
                        }
                        let ready = submit(
                            &shared.changes,
                            &shared,
                            &listing,
                            &table,
                            repo.clone(),
                            Query::CommitBlob(Box::new(query.clone())),
                            deadline,
                        )
                        .ok_or(PrepareError::Pending)?;
                        match ready.answer.as_ref() {
                            Answer::CommitBytes(bytes) => Ok(bytes.clone()),
                            answer => Err(answer_error(answer)),
                        }
                    };
                    match request {
                        Request::Open(params) => {
                            tracker_folder = Some(repo.root.clone());
                            let key = blob::PreviewKey::new(
                                query.clone(),
                                entry.row.target.path.clone(),
                                &listing,
                                &params,
                                &response_id,
                            );
                            let preview = if let Some(preview) = cache.preview(&key) {
                                preview
                            } else {
                                let bytes = read_bytes()?;
                                let listing = listing.clone();
                                let shared = shared.clone();
                                cache
                                    .render(key, move |render_id| {
                                        let policy = listing.policy.get().ok_or("file_busy")?;
                                        blob::preview(
                                            render_id,
                                            &shared,
                                            &policy.policy,
                                            &entry,
                                            &params,
                                            version,
                                            bytes,
                                        )
                                    })
                                    .ok_or(PrepareError::Pending)?
                            };
                            preview
                                .reply(&response_id, deadline)
                                .map_err(PrepareError::Error)?
                        }
                        Request::Chunk(params) => {
                            let bytes = read_bytes()?;
                            reply(
                                response_id,
                                blob::chunk(&params, &bytes, shared.access.max_bytes)?,
                            )
                        }
                        Request::Links(params) => {
                            if params.end_byte > read_bytes()?.size() {
                                return Err(PrepareError::Error("invalid_params"));
                            }
                            reply(
                                response_id,
                                ResponseResult::PaneFileLinks {
                                    version,
                                    links: Vec::new(),
                                    partial: false,
                                    retry_ms: None,
                                },
                            )
                        }
                        Request::Diff { .. } => unreachable!(),
                    }
                }
            };
            if table.is_retired() {
                return Err(PrepareError::Error("pane_not_found"));
            }
            if !listing.current_under(&shared.current()) {
                return Err(PrepareError::Pending);
            }
            Ok((
                result,
                tracker_folder.map(|folder| (folder, table, listing)),
            ))
        }
    };
    match resolve.resolve_with(scope, job).and_then(|result| {
        result
            .recv_timeout(remaining(deadline))
            .ok()
            .or_else(|| result.recv_timeout(remaining(*extended.get()?)).ok())
    }) {
        Some(Ok((result, Some((folder, table, listing))))) => {
            let issue_base = super::wait_for_issue_base(shared, &listing, &table, &folder);
            if table.is_retired() {
                return failure(id, "pane_not_found");
            }
            if !listing.current_under(&shared.current()) {
                return if shared.enabled() {
                    request.pending(id)
                } else {
                    failure(id, "named_files_off")
                };
            }
            super::super::open::add_issue_base(result, issue_base)
        }
        Some(Ok((result, None))) => result,
        Some(Err(PrepareError::Api(response))) => response,
        Some(Err(PrepareError::Error(code))) => failure(id, code),
        _ => request.pending(id),
    }
}
