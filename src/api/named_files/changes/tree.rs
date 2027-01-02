mod flat;
mod level;
pub(in crate::api::named_files) mod live;
mod state;

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use crate::api::schema::{
    ChangeCheckout, ChangeListReason, PaneTree, PaneTreeParams, ResponseResult, TreeChange,
    TreeEntry, TreeFolder, TreeListing,
};
use crate::api::ApiRequestSender;
use crate::platform::named_file::{CheckedDirectory, DirectoryEntry, Facts};

use super::super::policy::{ListedFile, Policy};
use super::super::policy_cache::PolicySnapshot;
use super::git_lane::{Ready, Submission};
use super::search::{index, Hold};
use super::{
    checkout_id, checkouts, chosen_checkout, failure, ms, remaining, reply, Answer, ChangedPath,
    Context, DiscoveryError, Listing, PaneFiles, PrepareError, Query, Repository, SharedNamedFiles,
    Work, HOLD, RETRY_MS,
};
pub(super) use state::Judgment;
pub(in crate::api::named_files) use state::TreeState;

pub(super) struct ReachJudgment<'a> {
    pub(super) source: Judgment,
    pub(super) at: Instant,
    pub(super) named_at: Option<Instant>,
    pub(super) reach: &'a checkouts::Reach,
    pub(super) changed: Vec<PathBuf>,
}

pub(super) fn remember_reach(
    table: &PaneFiles,
    policy: &PolicySnapshot,
    judgment: ReachJudgment<'_>,
    headers: impl IntoIterator<Item = (PathBuf, ChangeCheckout)>,
) {
    let rules = &policy.policy;
    let held = table.tree.held_scope();
    let mut reach = judgment.reach.clone();
    let newer: Vec<_> = held
        .named
        .into_iter()
        .filter(|(at, _)| judgment.named_at.is_none_or(|named_at| *at > named_at))
        .collect();
    let witnesses: Vec<_> = newer.iter().map(|(_, named)| named.clone()).collect();
    checkouts::extend_named_reach(&mut reach, &witnesses, table, rules);
    let newer: HashMap<_, _> = newer
        .iter()
        .map(|(at, named)| (&named.witness, *at))
        .collect();
    let named = reach
        .named
        .iter()
        .map(|witness| {
            let at = newer
                .get(&witness.witness)
                .copied()
                .unwrap_or_else(|| judgment.named_at.unwrap_or(judgment.at));
            (at, witness.clone())
        })
        .collect();
    let reached = |root: &Path| {
        checkouts::may_give(root, rules).is_ok_and(|repo| {
            reach
                .repositories
                .iter()
                .any(|held| held.common_dir == repo.common_dir)
        })
    };
    let mut headers: HashMap<_, _> = headers
        .into_iter()
        // Work checked the grant for each displayed checkout just
        // before handing over its header. Old witnesses still need a walk.
        .filter(|(root, _)| {
            matches!(judgment.source, Judgment::Work)
                && reach
                    .own
                    .iter()
                    .chain(&reach.family)
                    .any(|repo| &repo.root == root)
                || reached(root)
        })
        .collect();
    let mut changed = judgment.changed;
    if judgment.named_at.is_none() {
        for root in held.changed {
            if !changed.contains(&root) {
                changed.push(root);
            }
        }
    }
    changed.retain(|root| headers.contains_key(root) || reached(root));
    let main: Vec<_> = reach
        .repositories
        .iter()
        .filter_map(|repo| checkouts::main_checkout(repo, rules).ok().flatten())
        .collect();
    for repo in reach
        .own
        .iter()
        .chain(&reach.family)
        .chain(&reach.written)
        .chain(&reach.repositories)
        .chain(&main)
    {
        if !headers.contains_key(&repo.root) {
            if let Ok(branch) = super::checkout::index_branch(repo) {
                headers.insert(
                    repo.root.clone(),
                    ChangeCheckout {
                        id: checkout_id(&repo.root),
                        name: checkouts::folder_name(&repo.root),
                        branch,
                        default_branch: None,
                        on_default: false,
                    },
                );
            }
        }
    }
    let retained: HashSet<_> = held
        .roots
        .into_iter()
        .filter(|root| headers.contains_key(root) || reached(root))
        .collect();
    if super::repository::interrupted() {
        return;
    }
    table.tree.replace_reach(
        state::Memory {
            generation: policy.generation,
            judged_at: Some(judgment.at),
            own: reach.own.as_ref().map(|repo| repo.root.clone()),
            family: reach.family.iter().map(|repo| repo.root.clone()).collect(),
            written: reach.written.iter().map(|repo| repo.root.clone()).collect(),
            changed,
            main: main.into_iter().map(|repo| repo.root).collect(),
            named,
        },
        judgment.source,
        headers,
        &retained,
    );
}
use state::{flat_row, new_id, LevelKey};

const LEVEL_LIMIT: usize = 500;
const FLAT_LIMIT: usize = 200;
const WALK_LIMIT: usize = 5_000;
const WALK_DEPTH: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api::named_files) struct FlatRoot {
    folder: Arc<ListedFile>,
    live: bool,
}

#[derive(Clone)]
struct FlatListing {
    root: FlatRoot,
    files: Vec<crate::api::schema::FlatFile>,
    paths: HashMap<String, PathBuf>,
    total: usize,
    hidden: usize,
    truncated: bool,
}

struct Child {
    name: PathBuf,
    folder: bool,
    untracked: bool,
    disk_folder: bool,
}

struct DiskLevel {
    entries: Vec<Child>,
    total: usize,
    hidden: usize,
    truncated: bool,
    has_tracked: bool,
    directory: Option<Facts>,
}

struct Selected {
    table: Arc<PaneFiles>,
    policy: Arc<PolicySnapshot>,
    location: Location,
}

enum Location {
    Checkout(Box<CheckoutTarget>),
    Flat { root: FlatRoot, folder: TreeFolder },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FolderSource {
    RootOrNamed,
    Tracked,
    Disk,
}

struct CheckoutTarget {
    repo: Repository,
    folder: TreeFolder,
    relative: PathBuf,
    spelling: Option<PathBuf>,
    all_files: bool,
    source: FolderSource,
    directory: Facts,
    known: Option<ChangeCheckout>,
    submission: Option<Submission>,
    own: bool,
    grant: checkouts::Grant,
    named: Option<checkouts::NamedReach>,
}

fn reached(
    table: &PaneFiles,
    context: &Context,
    root: &Path,
    policy: &Policy,
) -> Result<Repository, PrepareError> {
    let judged_at = Instant::now();
    checkouts::reached_given(
        table,
        context,
        context.working_folder().as_deref(),
        root,
        policy,
    )
    .ok_or_else(|| {
        if context.reach.changing() || super::repository::interrupted() {
            return PrepareError::Pending;
        }
        table.tree.forget_checkout(root, judged_at);
        PrepareError::Error("checkout_unknown")
    })
}

fn prepare(
    context: Context,
    shared: &SharedNamedFiles,
    listing: Arc<Listing>,
    params: PaneTreeParams,
) -> Result<Selected, PrepareError> {
    let table = context
        .table
        .upgrade()
        .filter(|table| !table.is_retired())
        .ok_or(PrepareError::Error("pane_not_found"))?;
    let policy = listing.policy.get().ok_or(PrepareError::Pending)?;
    let rules = &policy.policy;
    let mut source = FolderSource::RootOrNamed;
    let all_files = params.all_files;
    let mut spelling = None;
    let mut named_witness = None;
    let (repo, relative) = if let Some(id) = &params.folder_id {
        let named = table.tree.lock().named_folder(id);
        if let Some(named) = named {
            let root = rules
                .named_folder(&named)
                .map_err(|_| PrepareError::Error("folder_unknown"))?;
            let repo = match Repository::discover(&root, rules) {
                Ok(repo) => repo,
                Err(DiscoveryError::Missing) if outside_repositories(&root) => {
                    return Ok(Selected {
                        location: Location::Flat {
                            folder: TreeFolder {
                                id: params.folder_id,
                                path: rules.display_spelling(&named.spelling),
                            },
                            root: FlatRoot {
                                folder: named,
                                live: false,
                            },
                        },
                        table,
                        policy,
                    });
                }
                Err(_) => return Err(PrepareError::Error("folder_unknown")),
            };
            if !table.tree.lock().opened(id) {
                return Err(PrepareError::Error("folder_unknown"));
            }
            let repo = reached(&table, &context, &repo.root, rules)?;
            named_witness = Some(checkouts::NamedReach::folder(repo.clone(), id.clone()));
            let relative = root
                .strip_prefix(&repo.root)
                .map_err(|_| PrepareError::Error("folder_unknown"))?
                .to_owned();
            if named.spelling.components().ne(root.components()) {
                spelling = Some(named.spelling.clone());
            }
            (repo, relative)
        } else {
            let (path, disk_folder) = table
                .changed_ids
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .folder(id)
                .ok_or(PrepareError::Error("folder_unknown"))?;
            let repo = reached(&table, &context, &path.checkout, rules)?;
            source = if disk_folder {
                FolderSource::Disk
            } else {
                FolderSource::Tracked
            };
            spelling = path.spelling;
            (repo, path.path)
        }
    } else {
        let repo = if let Some(id) = &params.checkout_id {
            let root = table
                .checkouts
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .root(id)
                .ok_or(PrepareError::Error("checkout_unknown"))?;
            let repo = reached(&table, &context, &root, rules)?;
            if checkout_id(&repo.root) != *id {
                return Err(PrepareError::Error("checkout_unknown"));
            }
            repo
        } else {
            match chosen_checkout(&context, &table, None, rules) {
                Ok((repo, _)) => repo,
                Err(error @ PrepareError::NoCheckout(_)) => {
                    if context.reach.blocked().iter().any(|row| row.own) {
                        return Err(error);
                    }
                    let Some(path) = context.working_folder() else {
                        return Err(error);
                    };
                    let Some(description) = live::describe(&path, rules) else {
                        return Err(error);
                    };
                    if description.closed.is_some() {
                        return Err(PrepareError::NoCheckout(ChangeListReason::NoCheckout));
                    }
                    return Ok(Selected {
                        location: Location::Flat {
                            root: FlatRoot {
                                folder: Arc::new(ListedFile {
                                    spelling: path.clone(),
                                    canonical: path,
                                }),
                                live: true,
                            },
                            folder: TreeFolder {
                                id: None,
                                path: description.path,
                            },
                        },
                        table,
                        policy,
                    });
                }
                Err(error) => return Err(error),
            }
        };
        (repo, PathBuf::new())
    };
    let grant =
        checkouts::Grant::check(&repo, rules).ok_or(PrepareError::Error("checkout_unknown"))?;
    let own = context.is_own_checkout(&repo, rules);
    // Check the folder's spelling even when its index and level are held.
    let absolute = repo.root.join(&relative);
    let display = spelling.as_deref().unwrap_or(&absolute);
    if !rules.allows_folder(&absolute, display)
        || spelling
            .as_ref()
            .is_some_and(|spelling| spelling.canonicalize().ok().as_ref() != Some(&absolute))
    {
        return Err(PrepareError::Error("folder_unknown"));
    }
    let directory = CheckedDirectory::open(&absolute)
        .and_then(|dir| dir.stamp())
        .map_err(|_| PrepareError::Error("folder_unknown"))?;
    let stamp = index::Stamp::read(&repo)
        .map_err(|_| PrepareError::NoCheckout(ChangeListReason::GitFailed))?;
    let known = shared.changes.held_checkout(&repo).map(|mut checkout| {
        if let Ok(branch) = super::checkout::index_branch(&repo) {
            checkout.on_default =
                checkout.default_branch.is_some() && checkout.default_branch == branch;
            checkout.branch = branch;
        }
        checkout
    });
    let submission = shared.changes.submit(Work {
        checkout_id: checkout_id(&repo.root),
        repo: repo.clone(),
        query: Query::Index(stamp),
        listing,
        owner: context.table,
        access: shared.access.clone(),
    });
    let folder = TreeFolder {
        id: params
            .folder_id
            .filter(|_| !relative.as_os_str().is_empty()),
        path: relative.to_string_lossy().into_owned(),
    };
    Ok(Selected {
        table,
        policy,
        location: Location::Checkout(Box::new(CheckoutTarget {
            repo,
            folder,
            relative,
            spelling,
            all_files,
            source,
            directory,
            known,
            submission,
            own,
            grant,
            named: named_witness,
        })),
    })
}

pub(in crate::api) fn handle_tree(
    id: String,
    params: PaneTreeParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    let start = Instant::now();
    let deadline = start + HOLD - Duration::from_millis(20);
    if params.checkout_id.is_some() && params.folder_id.is_some() {
        return failure(id, "invalid_params");
    }
    let listing = shared.current();
    if !listing.config.enabled || !cfg!(unix) {
        return failure(id, "named_files_off");
    }
    let resolve = shared
        .changes
        .pane_request(&id, &params.pane_id, api_tx, &listing, deadline);
    let lookup = {
        let shared = shared.clone();
        move |context: Context, listing: Arc<Listing>| {
            let selected = prepare(context, &shared, listing.clone(), params)?;
            if let Location::Flat { root, folder } = &selected.location {
                let key = folder
                    .id
                    .clone()
                    .unwrap_or_else(|| checkout_id(&root.folder.canonical));
                let cached = selected
                    .table
                    .tree
                    .lock()
                    .flats
                    .cached(&key, selected.policy.generation);
                if let Some(list) = cached {
                    // Probe a cached page on the resolver lane, outside the
                    // table lock. A folder may now contain its own checkout.
                    if !list.still_flat() {
                        selected.table.tree.lock().flats.expire(&list);
                    }
                }
            }
            Ok((listing, selected))
        }
    };
    let selected = resolve
        .resolve(lookup)
        .and_then(|receive| receive.recv_timeout(remaining(deadline)).ok());
    let mut result = pending();
    let (
        listing,
        Selected {
            table,
            policy,
            location,
        },
    ) = match selected {
        Some(Ok(selected)) => selected,
        Some(Err(PrepareError::Api(response))) => return response,
        Some(Err(PrepareError::Error(code))) => return failure(id, code),
        Some(Err(PrepareError::NoCheckout(reason))) => {
            result.reason = Some(reason);
            return tree_reply(id, settle(result), start);
        }
        Some(Err(PrepareError::RepositoryRefused)) => {
            result.reason = Some(ChangeListReason::NoCheckout);
            return tree_reply(id, settle(result), start);
        }
        None | Some(Err(PrepareError::Pending)) => return tree_reply(id, result, start),
    };
    let rendered = match location {
        Location::Checkout(target) => {
            let CheckoutTarget {
                repo,
                folder,
                relative,
                spelling,
                all_files,
                source,
                directory,
                known,
                submission,
                own,
                grant,
                named,
            } = *target;
            result.checkout = known;
            let query = CheckoutLevel {
                repo,
                folder,
                relative,
                spelling,
                all_files,
                source,
                directory,
                own,
                grant,
                named,
                judged_at: start,
                deadline,
                shared,
                listing: &listing,
                policy: &policy,
                table: &table,
            };
            query.render(result, submission)
        }
        Location::Flat { root, folder } => {
            render_flat(result, root, folder, &table, &policy, shared, deadline)
        }
    };
    if table.is_retired() {
        return failure(id, "pane_not_found");
    }
    let current = shared.current();
    if !current.config.enabled {
        return failure(id, "named_files_off");
    }
    if !listing.current_under(&current)
        || listing
            .policy
            .get()
            .is_none_or(|current| current.generation != policy.generation)
    {
        return tree_reply(id, pending(), start);
    }
    match rendered {
        Ok(result) => tree_reply(id, result, start),
        Err(code) => failure(id, code),
    }
}

fn pending() -> PaneTree {
    PaneTree {
        listing: None,
        checkout: None,
        total: None,
        more: None,
        hidden: None,
        truncated: false,
        partial: true,
        age_ms: 0,
        took_ms: 0,
        retry_ms: Some(RETRY_MS),
        reason: None,
    }
}

fn settle(mut result: PaneTree) -> PaneTree {
    result.partial = false;
    result.retry_ms = None;
    result
}

fn tree_reply(id: String, mut result: PaneTree, start: Instant) -> String {
    if !result.partial {
        result.took_ms = ms(start.elapsed());
    }
    reply(id, ResponseResult::PaneTree(result))
}

struct CheckoutLevel<'a> {
    repo: Repository,
    folder: TreeFolder,
    relative: PathBuf,
    spelling: Option<PathBuf>,
    all_files: bool,
    source: FolderSource,
    directory: Facts,
    own: bool,
    judged_at: Instant,
    grant: checkouts::Grant,
    named: Option<checkouts::NamedReach>,
    deadline: Instant,
    shared: &'a SharedNamedFiles,
    listing: &'a Arc<Listing>,
    policy: &'a Arc<PolicySnapshot>,
    table: &'a PaneFiles,
}

impl CheckoutLevel<'_> {
    fn render(
        &self,
        mut result: PaneTree,
        submission: Option<Submission>,
    ) -> Result<PaneTree, &'static str> {
        let Some(submission) = submission else {
            return Ok(result);
        };
        if result.checkout.is_none() {
            result.checkout = submission
                .flight
                .as_ref()
                .and_then(|flight| flight.checkout())
                .cloned();
        }
        let cached = submission.kept.is_some();
        let Some(ready) = submission.kept.or_else(|| {
            submission
                .flight?
                .wait(remaining(self.deadline).min(Duration::from_millis(5)))
        }) else {
            return Ok(result);
        };
        let Answer::Indexed(index) = ready.answer.as_ref() else {
            match ready.answer.as_ref() {
                Answer::Superseded => return Ok(result),
                Answer::RepositoryRefused => return Err("checkout_unknown"),
                _ => result.reason = Some(ChangeListReason::GitFailed),
            }
            return Ok(settle(result));
        };
        if result.checkout.is_none() {
            result.checkout = index.checkout.clone();
        }
        let snapshot = self.listing.clone();
        let shared = self.shared.clone();
        let hold = Hold {
            deadline: self.deadline,
            cancelled: &|| false,
        };
        let all_files = self.all_files
            || (self.source == FolderSource::Disk && !index.tracks_folder(&self.relative));
        let allowed = if all_files {
            None
        } else {
            let allowed = index::verdicts(
                &ready.answer,
                &self.repo.root,
                self.policy,
                move || snapshot.current_under(&shared.current()),
                hold,
            );
            let allowed = match allowed {
                Ok(allowed) => allowed,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                    ) =>
                {
                    return Ok(result)
                }
                Err(_) => {
                    result.reason = Some(ChangeListReason::GitFailed);
                    return Ok(settle(result));
                }
            };
            Some(allowed)
        };
        let key = LevelKey {
            all_files,
            answer: Arc::downgrade(&ready.answer),
            generation: self.policy.generation,
            folder: self.relative.clone(),
            directory: self.directory,
            spelling: self.spelling.clone(),
        };
        let job = self.table.tree.lock().level_job(
            key,
            &self.shared.changes,
            self.table,
            self.policy.policy.in_area(&self.repo.root),
            {
                let policy = self.policy.clone();
                let answer = ready.answer.clone();
                let folder = self.relative.clone();
                let spelling = self.spelling.clone();
                let root = self.repo.root.clone();
                move || {
                    let Answer::Indexed(index) = answer.as_ref() else {
                        return None;
                    };
                    let alias = |path: &Path| {
                        spelling
                            .as_ref()
                            .zip(path.strip_prefix(&folder).ok())
                            .is_some_and(|(spelling, relative)| {
                                policy.policy.allows_spelling(&spelling.join(relative))
                            })
                    };
                    if all_files {
                        return level::all_files(
                            &root.join(&folder),
                            spelling.as_deref(),
                            index,
                            &folder,
                            &policy.policy,
                        )
                        .ok();
                    }
                    let level = index.level(
                        &folder,
                        allowed.as_deref(),
                        spelling.as_ref().map(|_| &alias as &dyn Fn(&Path) -> bool),
                    );
                    judge_level(
                        &root.join(folder),
                        spelling.as_deref(),
                        level,
                        &policy.policy,
                    )
                    .ok()
                }
            },
        );
        let Some(job) = job else { return Ok(result) };
        let Some(judged) = job.wait(self.deadline) else {
            return Ok(result);
        };
        self.table.tree.lock().forget_level(&job);
        let Ok((_, judged)) = judged else {
            return Err("folder_unknown");
        };
        if judged.directory != Some(self.directory) {
            return Ok(result);
        }
        if !judged.has_tracked && self.source == FolderSource::Tracked && !judged.truncated {
            return Err("folder_unknown");
        }
        if remaining(self.deadline).is_zero() {
            return Ok(result);
        }
        let changed = self.shared.changes.changed_list(&self.repo, self.listing);
        let entries = self.publish(&judged, changed.as_ref());
        result.total = Some(judged.total);
        result.more = Some(judged.total.saturating_sub(entries.len()));
        result.hidden = Some(judged.hidden);
        result.truncated = judged.truncated;
        result.age_ms = if cached {
            ms(ready.finished.elapsed())
        } else {
            0
        };
        if let Some(checkout) = &result.checkout {
            self.table
                .checkouts
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .grant(std::slice::from_ref(&self.grant));
            self.table.tree.remember_checkout(
                self.policy.generation,
                self.judged_at,
                &self.grant,
                checkout,
                self.own,
                self.named.clone(),
            );
        }
        result.listing = Some(TreeListing::Tree {
            folder: self.folder.clone(),
            entries,
        });
        Ok(settle(result))
    }

    fn publish(&self, judged: &DiskLevel, changed: Option<&Ready>) -> Vec<TreeEntry> {
        let mut files = HashMap::new();
        let report = changed.and_then(|ready| match ready.answer.as_ref() {
            Answer::Listed(report) => Some(report),
            _ => None,
        });
        if let Some(report) = report {
            for row in &report.rows {
                let Ok(relative) = row.target.path.strip_prefix(&self.relative) else {
                    continue;
                };
                let mut parts = relative.components();
                let Some(name) = parts.next() else { continue };
                if parts.next().is_none() {
                    files.insert(
                        name.as_os_str(),
                        TreeChange {
                            kind: row.target.kind,
                            added: row.counts.map(|(added, _)| added),
                            removed: row.counts.map(|(_, removed)| removed),
                        },
                    );
                }
            }
        }
        let mut ids = self
            .table
            .changed_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let entries: Vec<_> = judged
            .entries
            .iter()
            .filter_map(|child| {
                let Child {
                    name,
                    folder,
                    untracked,
                    disk_folder,
                } = child;
                let path = self.relative.join(name);
                let changed = if *folder {
                    report
                        .map(|report| descendants(&report.work_paths, &path))
                        .filter(|count| *count > 0)
                } else {
                    None
                };
                let id = ids.remember_kind(
                    ChangedPath {
                        checkout: self.repo.root.clone(),
                        path,
                        spelling: self.spelling.as_ref().map(|spelling| spelling.join(name)),
                    },
                    *folder,
                    *disk_folder,
                )?;
                let entry = if *folder {
                    TreeEntry::Folder {
                        untracked: *untracked,
                        id,
                        name: name.to_string_lossy().into_owned(),
                        changed,
                    }
                } else {
                    TreeEntry::File {
                        untracked: *untracked,
                        id,
                        name: name.to_string_lossy().into_owned(),
                        change: files.remove(name.as_os_str()),
                    }
                };
                Some(entry)
            })
            .collect();
        ids.evict_oldest_except(
            entries
                .iter()
                .map(|entry| match entry {
                    TreeEntry::Folder { id, .. } | TreeEntry::File { id, .. } => id.as_str(),
                })
                .chain(self.folder.id.as_deref()),
        );
        entries
    }
}

fn descendants(paths: &[PathBuf], folder: &Path) -> usize {
    let mut bound = folder.as_os_str().as_encoded_bytes().to_vec();
    bound.push(b'/');
    let start =
        paths.partition_point(|path| path.as_os_str().as_encoded_bytes() < bound.as_slice());
    if let Some(last) = bound.last_mut() {
        *last = b'0';
    }
    paths[start..].partition_point(|path| path.as_os_str().as_encoded_bytes() < bound.as_slice())
}

fn judge_level(
    absolute: &Path,
    spelling: Option<&Path>,
    level: index::LevelPaths,
    policy: &Policy,
) -> io::Result<DiskLevel> {
    let dir = CheckedDirectory::open(absolute)?;
    let stamp = dir.stamp()?;
    let mut result = DiskLevel {
        entries: Vec::new(),
        total: level.folders.len() + level.files.len(),
        hidden: level.hidden,
        truncated: level.truncated,
        has_tracked: level.has_tracked,
        directory: None,
    };
    for (path, folder) in level
        .folders
        .into_iter()
        .map(|path| (path, true))
        .chain(level.files.into_iter().map(|path| (path, false)))
    {
        if result.entries.len() == LEVEL_LIMIT {
            break;
        }
        let canonical = absolute.join(&path);
        let spelled = spelling.map_or_else(|| canonical.clone(), |root| root.join(&path));
        let visible = if folder {
            policy.allows_folder(&canonical, &spelled)
        } else {
            policy.allows_spelling(&spelled)
        };
        let give = visible
            && match dir.entry(path.as_os_str()) {
                Ok(DirectoryEntry::Folder) => folder,
                Ok(DirectoryEntry::File | DirectoryEntry::Link) => !folder,
                Err(error) => !folder && error.kind() == io::ErrorKind::NotFound,
                Ok(DirectoryEntry::Other) => false,
            };
        if give {
            result.entries.push(Child {
                name: path,
                folder,
                untracked: false,
                disk_folder: false,
            });
        } else {
            result.total -= 1;
            result.hidden += 1;
        }
    }
    if dir.stamp()? == stamp && CheckedDirectory::open(absolute)?.stamp()? == stamp {
        result.directory = Some(stamp);
    }
    Ok(result)
}

fn render_flat(
    mut result: PaneTree,
    root: FlatRoot,
    folder: TreeFolder,
    table: &PaneFiles,
    policy: &Arc<PolicySnapshot>,
    shared: &SharedNamedFiles,
    deadline: Instant,
) -> Result<PaneTree, &'static str> {
    // Named ids and path keys have distinct prefixes. A walk for a previous
    // working directory can finish after the pane has moved.
    let key = folder
        .id
        .clone()
        .unwrap_or_else(|| checkout_id(&root.folder.canonical));
    let id = key.as_str();
    let request = {
        let mut state = table.tree.lock();
        if folder.id.is_some() && state.named_folder(id).is_none() {
            return Err("folder_unknown");
        }
        state.flats.request(
            id,
            policy.generation,
            &shared.changes,
            table,
            policy.policy.in_area(&root.folder.canonical),
            {
                let policy = policy.clone();
                move || walk_flat(root, &policy.policy).ok()
            },
        )
    };
    let ready = match request {
        Some(flat::Request::Cached(finished, listing)) => Some(Ok((finished, listing))),
        Some(flat::Request::Walking(job)) => {
            let finished = job.wait(deadline).is_some();
            let mut state = table.tree.lock();
            if folder.id.is_some() && state.named_folder(id).is_none() {
                return Err("folder_unknown");
            }
            finished
                .then(|| state.flats.response(id, policy.generation))
                .flatten()
        }
        None => None,
    };
    let Some(ready) = ready else {
        return Ok(result);
    };
    match ready {
        Ok((finished, list)) => {
            result.total = Some(list.total);
            result.more = Some(list.total.saturating_sub(list.files.len()));
            result.hidden = Some(list.hidden);
            result.truncated = list.truncated;
            result.age_ms = ms(finished.elapsed());
            result.listing = Some(TreeListing::Flat {
                folder,
                files: list.files.clone(),
            });
        }
        Err(_) => result.reason = Some(ChangeListReason::GitFailed),
    }
    Ok(settle(result))
}

/// Check metadata markers without discovering a repository through a link.
/// An unreadable directory or marker is treated as occupied.
fn repository_marker(dir: &CheckedDirectory) -> bool {
    let present = |name| {
        !matches!(
            dir.entry(OsStr::new(name)),
            Err(error) if error.kind() == io::ErrorKind::NotFound
        )
    };
    present(".git")
        || (present("HEAD") && present("objects") && (present("refs") || present("reftable")))
}

pub(in crate::api::named_files) fn outside_repositories(path: &Path) -> bool {
    path.ancestors()
        .filter(|path| path.parent().is_some())
        .all(|ancestor| CheckedDirectory::open(ancestor).is_ok_and(|dir| !repository_marker(&dir)))
}

impl FlatListing {
    fn still_flat(&self) -> bool {
        let root = &self.root.folder.canonical;
        let mut checked = std::collections::HashSet::new();
        for path in self.paths.values() {
            for dir in path.ancestors().skip(1) {
                if dir == root || !checked.insert(dir) {
                    break;
                }
                if !CheckedDirectory::open(dir).is_ok_and(|opened| !repository_marker(&opened)) {
                    return false;
                }
            }
        }
        true
    }
}

pub(in crate::api::named_files) fn flat_file_allowed(
    policy: &Policy,
    source: &FlatRoot,
    context: Option<&Context>,
    file: &ListedFile,
) -> bool {
    let root = &source.folder.canonical;
    (!source.live
        || (context.and_then(Context::working_folder).as_ref() == Some(root)
            && live::check(root, policy).is_ok()))
        && file.canonical.starts_with(root)
        && file
            .canonical
            .parent()
            .zip(file.spelling.parent())
            .is_some_and(|(canonical, spelling)| {
                canonical
                    .ancestors()
                    .zip(spelling.ancestors())
                    .take_while(|(path, _)| path.starts_with(root))
                    .all(|(canonical, spelling)| policy.allows_folder(canonical, spelling))
                    && outside_repositories(canonical)
            })
}

struct Walk<'a> {
    policy: &'a Policy,
    visited: usize,
    hidden: usize,
    truncated: bool,
    files: Vec<(PathBuf, Facts)>,
}

impl Walk<'_> {
    fn folder(
        &mut self,
        folder: &Path,
        spelling: &Path,
        dir: CheckedDirectory,
        depth: usize,
    ) -> io::Result<()> {
        if repository_marker(&dir) {
            return Ok(());
        }
        for name in dir.names()? {
            self.visited += 1;
            let path = folder.join(&name);
            let alias = spelling.join(&name);
            let kind = dir.entry(&name);
            let visible = match kind {
                Ok(DirectoryEntry::Folder) => self.policy.allows_folder(&path, &alias),
                _ => self.policy.allows_canonical(&path) && self.policy.allows_spelling(&alias),
            };
            if !visible {
                self.hidden += 1;
            } else {
                match kind {
                    Ok(DirectoryEntry::Folder)
                        if depth < WALK_DEPTH && self.visited < WALK_LIMIT =>
                    {
                        if let Ok(child) = dir.child(&name) {
                            let _ = self.folder(&path, &alias, child, depth + 1);
                        }
                    }
                    Ok(DirectoryEntry::Folder) => self.truncated = true,
                    Ok(DirectoryEntry::File) => {
                        if let Ok(facts) = dir.file_facts(&name) {
                            self.files.push((path, facts));
                        }
                    }
                    _ => {}
                }
            }
            if self.visited >= WALK_LIMIT {
                self.truncated = true;
                break;
            }
        }
        Ok(())
    }
}

fn walk_flat(source: FlatRoot, policy: &Policy) -> io::Result<FlatListing> {
    let named = &source.folder;
    let root = &named.canonical;
    let start = Instant::now();
    let mut walk = Walk {
        policy,
        visited: 0,
        hidden: 0,
        truncated: false,
        files: Vec::new(),
    };
    if !outside_repositories(root) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    walk.folder(root, &named.spelling, CheckedDirectory::open(root)?, 0)?;
    walk.files.sort_unstable_by(|(a, left), (b, right)| {
        right
            .modified_ms
            .cmp(&left.modified_ms)
            .then_with(|| a.as_os_str().cmp(b.as_os_str()))
    });
    let total = walk.files.len();
    let mut files = Vec::new();
    let mut paths = HashMap::new();
    for (path, facts) in walk.files.into_iter().take(FLAT_LIMIT) {
        let id = new_id("ff").ok_or(io::ErrorKind::Other)?;
        let relative = path
            .strip_prefix(root)
            .map_err(|_| io::ErrorKind::InvalidData)?;
        files.push(flat_row(id.clone(), relative, facts));
        paths.insert(id, path);
    }
    tracing::debug!(
        visited = walk.visited,
        took_ms = ms(start.elapsed()),
        "read flat folder"
    );
    Ok(FlatListing {
        root: source,
        files,
        paths,
        total,
        hidden: walk.hidden,
        truncated: walk.truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{named_files::ConfirmedMark, schema::NamedFilePart};

    fn batch(names: impl IntoIterator<Item = usize>) -> Vec<ConfirmedMark> {
        names
            .into_iter()
            .enumerate()
            .map(|(line, index)| {
                let name = format!("folder-{index}/");
                ConfirmedMark {
                    file: Arc::new(ListedFile {
                        canonical: name.as_str().into(),
                        spelling: name.as_str().into(),
                    }),
                    parts: vec![NamedFilePart {
                        line,
                        start: 0,
                        end: name.len(),
                        text: name.clone(),
                    }],
                    space_at_break: false,
                    at: None,
                    printed: name.into(),
                }
            })
            .collect()
    }

    #[test]
    fn named_folders_evict_the_first_printed_folder_in_a_read() {
        let pane = PaneFiles::default();
        let (_, first) = pane.publish_marks(Vec::new(), batch(0..129), &[]);
        assert_eq!(first.len(), 128);
        assert_eq!(first[0].parts[0].text, "folder-1/");
        for start in [129, 257, 385] {
            pane.publish_marks(Vec::new(), batch(start..start + 128), &[]);
        }
        pane.publish_marks(Vec::new(), batch([513]), &[]);
        let tree = pane.tree.lock();
        assert!(tree.named_folder(&first[0].id).is_none());
        assert!(tree.named_folder(&first[1].id).is_some());
    }

    #[test]
    fn named_folders_keep_every_id_published_in_a_full_table_batch() {
        let pane = PaneFiles::default();
        let (_, first) = pane.publish_marks(Vec::new(), batch(0..128), &[]);
        for start in [128, 256, 384] {
            pane.publish_marks(Vec::new(), batch(start..start + 128), &[]);
        }
        let (_, marks) = pane.publish_marks(Vec::new(), batch([0, 512, 2, 513, 0]), &[]);
        assert_eq!(marks.len(), 5);
        assert_eq!(marks[0].id, first[0].id);
        assert_eq!(marks[2].id, first[2].id);
        assert_eq!(marks[4].id, first[0].id);
        let tree = pane.tree.lock();
        assert!(marks
            .iter()
            .all(|mark| tree.named_folder(&mark.id).is_some()));
        for index in [1, 3] {
            assert!(tree.named_folder(&first[index].id).is_none());
        }
    }
}
